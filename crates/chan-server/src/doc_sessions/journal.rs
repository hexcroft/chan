//! A document recovery record's journal: the frames appended beside the
//! record, one for every batch of edits accepted after it, and the judgement
//! and replay of a journal's bytes over the record.
//!
//! The framing is [`chan_workspace::journal_frames`]. Each frame's payload is
//! one JSON object, told by its `k`:
//!
//! - `journal`, always the first frame: the id its record names and the
//!   record's version (`base`);
//! - `batch`: one accepted push or whole-text write, the version it is based
//!   on, its updates (the wire's [`UpdateJson`], one a version) and the
//!   SHA-256 of the text after it, omitted past [`HASHED_TEXT_LIMIT`];
//! - `intent`: a flush is about to publish exactly these bytes as that
//!   version's text ([`Intent`]);
//! - `cancel`: that intent was not published and is withdrawn.
//!
//! An intent that carries a guard ([`JudgedUpload`]) is written in a record
//! alone, and a replay never lets a later `cancel` or unguarded `intent`
//! frame take its place.
//!
//! A record names, by a random id, the one journal that may extend it. A
//! journal alone, or beside a record that names another id or none, means
//! nothing, whatever its payloads say ([`judge`]). Everything here is pure:
//! no file is opened, read or written.

use std::borrow::Cow;
use std::fmt::Write as _;

use chan_workspace::journal_frames::{self, End, FrameError, FILE_LIMIT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::changes::{self, ApplyError, Effect, Folded, UpdateJson};
use super::lineage::{self, Eviction};

/// The most batches one journal holds, as many as the update log's ring
/// holds updates.
pub(crate) const BATCH_LIMIT: usize = 512;

/// The longest text, in bytes, a batch carries the SHA-256 of; past it the
/// hash is omitted, so that a push into a large text costs no pass over it.
pub(crate) const HASHED_TEXT_LIMIT: usize = 2 * 1024 * 1024;

/// A flush's word that it is about to publish exactly these bytes as a
/// version's text: the version, the bytes' length and their SHA-256 in
/// lowercase hex. A record carries the same object in its `intent` field.
///
/// `judged_upload` is the guard of a publication that replaces one file
/// pinned by an open handle ([`JudgedUpload`]). An ordinary flush's intent
/// carries none, and the field is then left out of what is written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Intent {
    pub(crate) version: u64,
    pub(crate) len: u64,
    pub(crate) sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) judged_upload: Option<JudgedUpload>,
}

/// The guard an intent carries in its `judged_upload` field. A judged
/// publication replaces the one file an open handle pinned before its text
/// was taken in. Once that handle is gone, a file with the same time and
/// bytes at the name cannot be told from the one it pinned, so guarded work
/// is never published again by time and bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JudgedUpload {
    /// An outstanding publication that only a judged publication, or the
    /// file itself holding exactly the intent's bytes, settles: it is never
    /// withdrawn, cancelled or published again without a judgment.
    Pending,
    /// No publication: the mark of a conflict that only an explicit
    /// resolution ends. Its version, length and SHA-256 are those of the
    /// authority in the conflicted record that carries it.
    Held,
}

impl Intent {
    /// The intent to publish `text` as `version`'s text.
    pub(crate) fn of(version: u64, text: &str) -> Self {
        Self {
            version,
            len: text.len() as u64,
            sha256: sha256_hex(text.as_bytes()),
            judged_upload: None,
        }
    }

    /// The guarded intent of a judged publication of `text` as `version`'s
    /// text ([`JudgedUpload::Pending`]).
    pub(crate) fn pending(version: u64, text: &str) -> Self {
        Self {
            judged_upload: Some(JudgedUpload::Pending),
            ..Self::of(version, text)
        }
    }

    /// The mark of a protected conflict whose record holds `text` at
    /// `version` as its authority ([`JudgedUpload::Held`]).
    pub(crate) fn held(version: u64, text: &str) -> Self {
        Self {
            judged_upload: Some(JudgedUpload::Held),
            ..Self::of(version, text)
        }
    }

    /// The mark of a protected conflict before it is bound to the text of
    /// the record it is written in: the record's writer binds it once that
    /// text is in the record, off every lock, since binding hashes the text.
    pub(crate) fn held_unbound() -> Self {
        Self {
            version: 0,
            len: 0,
            sha256: String::new(),
            judged_upload: Some(JudgedUpload::Held),
        }
    }

    /// Whether this is a guarded outstanding publication.
    pub(crate) fn is_pending(&self) -> bool {
        self.judged_upload == Some(JudgedUpload::Pending)
    }

    /// Whether this is a protected conflict's mark, which is no publication.
    pub(crate) fn is_held(&self) -> bool {
        self.judged_upload == Some(JudgedUpload::Held)
    }

    /// Whether this names `text` as `version`'s text: that version, the
    /// text's length and its SHA-256.
    pub(crate) fn names(&self, version: u64, text: &str) -> bool {
        self.version == version
            && self.len == text.len() as u64
            && self.sha256 == sha256_hex(text.as_bytes())
    }
}

/// Wire spelling of an update on disk. A legacy entry has no sequence.
#[derive(Debug, Serialize, Deserialize)]
struct Entry<'a> {
    #[serde(flatten)]
    update: Cow<'a, UpdateJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Sighting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eviction: Option<Eviction>,
}

/// One frame's payload.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
enum Payload<'a> {
    Journal {
        id: Cow<'a, str>,
        base: u64,
    },
    Batch {
        base: u64,
        updates: Vec<Entry<'a>>,
        #[serde(flatten)]
        sighting: Sighting,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    Intent(Intent),
    Cancel {
        version: u64,
    },
}

/// Why a journal frame is not made.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FrameRefused {
    /// The payload does not fit a frame.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// A batch holds at least one update.
    #[error("a journal batch holds no update")]
    EmptyBatch,
    /// The payload does not encode as JSON.
    #[error("a journal payload does not encode: {0}")]
    Encode(#[from] serde_json::Error),
}

/// A new journal id: 32 lowercase hex digits of 128 random bits, from the
/// generator a session's epoch comes from.
pub(crate) fn new_id() -> String {
    super::mint_epoch()
}

/// A journal's first bytes: the magic and the `journal` frame naming `id`
/// and the version (`base`) of the record that names it.
pub(crate) fn start(id: &str, base: u64) -> Result<Vec<u8>, FrameRefused> {
    let mut bytes = journal_frames::MAGIC.to_vec();
    bytes.extend(encode(&Payload::Journal {
        id: Cow::Borrowed(id),
        base,
    })?);
    Ok(bytes)
}

/// The `batch` frame of `updates` accepted at version `base`, which make
/// `text`; the frame carries `text`'s SHA-256 while it is within
/// [`HASHED_TEXT_LIMIT`] bytes. A batch with no update is refused.
#[cfg(test)]
pub(crate) fn batch_frame(
    base: u64,
    updates: &[UpdateJson],
    text: &str,
) -> Result<Vec<u8>, FrameRefused> {
    accepted_batch(base, updates, text, None, Sighting::default())
}

/// Called only after admission has checked every sequence number. Retain
/// each number on its own entry so replay and the wire have one meaning.
pub(super) fn accepted_batch(
    base: u64,
    updates: &[UpdateJson],
    text: &str,
    first: Option<u64>,
    sighting: Sighting,
) -> Result<Vec<u8>, FrameRefused> {
    if updates.is_empty() {
        return Err(FrameRefused::EmptyBatch);
    }
    let updates = updates
        .iter()
        .enumerate()
        .map(|(offset, update)| Entry {
            update: Cow::Borrowed(update),
            seq: first.map(|n| n + offset as u64),
        })
        .collect();
    encode(&Payload::Batch {
        base,
        updates,
        sighting,
        sha256: lineage::text_hash(text),
    })
}

/// The `intent` frame of `intent`.
pub(crate) fn intent_frame(intent: &Intent) -> Result<Vec<u8>, FrameRefused> {
    encode(&Payload::Intent(intent.clone()))
}

/// The `cancel` frame withdrawing the intent for `version`.
pub(crate) fn cancel_frame(version: u64) -> Result<Vec<u8>, FrameRefused> {
    encode(&Payload::Cancel { version })
}

/// Whether a frame of `frame_len` bytes may be appended to a journal of
/// `bytes` bytes holding `batches` batches: the journal stays within
/// [`FILE_LIMIT`] bytes and holds fewer than [`BATCH_LIMIT`] batches before
/// it, whatever the frame's kind. A frame that does not fit is never
/// written; its writer writes a whole record instead.
pub(crate) fn fits(bytes: usize, batches: usize, frame_len: usize) -> bool {
    batches < BATCH_LIMIT
        && bytes
            .checked_add(frame_len)
            .is_some_and(|total| total <= FILE_LIMIT)
}

fn encode(payload: &Payload<'_>) -> Result<Vec<u8>, FrameRefused> {
    Ok(journal_frames::frame(&serde_json::to_vec(payload)?)?)
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// What one batch makes of a document's head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Advanced {
    /// The text after the batch, or [`Effect::Unchanged`] where no update
    /// inserted or deleted anything.
    pub(crate) text: Effect,
    /// The head's version after the batch.
    pub(crate) version: u64,
}

/// Advance a document's head (`text`, of UTF-16 length `len16`, at
/// `version`) by one accepted batch: `updates` folded in order under
/// `budget` with the applier, all or nothing, each taking one version. The
/// one function a live push and a replay advance a head with.
///
/// Between two updates `go_on` is asked whether to go on, as
/// [`changes::fold`] asks it; where it says no, nothing of the batch is
/// answered (`None`). A push asks its deadline; a replay always goes on.
///
/// A conflicted document's conflict names the head's version as its
/// `authority_version`, so it follows the version this answers: a push into
/// a conflict and a replay of one move it alike.
pub(crate) fn advance(
    text: &str,
    len16: u64,
    version: u64,
    updates: &[UpdateJson],
    budget: u64,
    go_on: impl FnMut() -> bool,
) -> Result<Option<Advanced>, ApplyError> {
    let text = match changes::fold(text, len16, updates, budget, go_on)? {
        Folded::Unchanged => Effect::Unchanged,
        Folded::Changed(applied) => Effect::Changed(applied),
        Folded::Stopped => return Ok(None),
    };
    Ok(Some(Advanced {
        text,
        version: version.saturating_add(updates.len() as u64),
    }))
}

/// What is known of the record a journal sits beside.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RecordView<'a> {
    /// The id of the one journal that may extend the record; none in a
    /// record written before journals.
    pub(crate) journal: Option<&'a str>,
    /// The record's version (`authority_version`).
    pub(crate) version: u64,
    /// The record's text, its line ends already normalised to `\n`.
    pub(crate) text: &'a str,
    /// The text's UTF-16 length.
    pub(crate) len16: u64,
    /// The record's write budget, which every replayed update is folded
    /// under.
    pub(crate) write_budget: u64,
    /// Whether the record's lifecycle is conflicted.
    pub(crate) conflicted: bool,
    /// The record's `intent` field.
    pub(crate) intent: Option<&'a Intent>,
}

/// What a journal's bytes are, beside what is known of its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Judgement {
    /// Not the record's, and its framing is whole or ends torn: its caller
    /// removes it, and nothing of it is read.
    Void,
    /// Not the record's, and its framing is damaged: its caller preserves it
    /// and then removes it. It is never replayed.
    DamagedStray,
    /// The record's, and a frame it verifies breaks a rule of the replay,
    /// told by the text: its caller preserves the journal and uses the
    /// record alone.
    ContentDamage(String),
    /// The record's, replayed over the record's text.
    Replayed(Replayed),
}

/// The verified suffix is bounded by the journal byte limit. Keep the
/// text proof for each batch end, even when that batch predates receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Batch {
    pub updates: Vec<UpdateJson>,
    pub sequences: Vec<Option<u64>>,
    pub hash: Option<String>,
    pub sighting: Sighting,
}

/// A journal replayed over its record's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replayed {
    pub(super) suffix: Vec<Batch>,
    /// The text after the batches and its UTF-16 length, or
    /// [`Effect::Unchanged`] where no batch changed the record's text.
    pub(crate) text: Effect,
    /// The head's version after the batches.
    pub(crate) version: u64,
    /// For a conflicted record, the `authority_version` its conflict names
    /// after the replay: the head's, as a live push into a conflict moves it.
    /// None for a record that is not conflicted.
    pub(crate) conflict_version: Option<u64>,
    /// How many batches were replayed.
    pub(crate) batches: usize,
    /// How many bytes of the journal the replayed frames and the magic
    /// cover; a writer that goes on appending counts from these and
    /// `batches`.
    pub(crate) bytes: usize,
    /// Whether the framing is damaged after the replayed frames: a frame
    /// fails its check and a later one verifies. Its caller preserves the
    /// journal before it uses the replay.
    pub(crate) damaged_after: bool,
    /// The outstanding intent: the journal's last `intent` or `cancel` frame
    /// where it has one, a `cancel` meaning none, else the record's field. A
    /// guarded intent, the record's or a frame's, stands over every later
    /// `cancel` and over every later `intent` frame that carries no guard.
    pub(crate) intent: Option<Intent>,
}

/// Judge a journal's bytes beside what is known of its record, `None` for a
/// journal with no record.
///
/// Whether the journal is the record's is decided first, from the framing and
/// the first frame alone: it is the record's only where its first frame verifies, is
/// a `journal` frame and names the id the record names, read from its kind and
/// its id alone. Any other journal is [`Judgement::Void`], or
/// [`Judgement::DamagedStray`] where its framing is damaged, and none of its
/// later payloads is read. The record's journal whose first frame's `base` is
/// missing or invalid is [`Judgement::ContentDamage`].
///
/// The record's journal has its frames that verify, up to the first that
/// does not, replayed over the record's text: the `journal` frame's `base`
/// is the record's version; each `batch` is based on the running version,
/// holds at least one update and is folded under the record's write budget,
/// each update taking one version; the last batch replayed carries the
/// replayed text's SHA-256, which may be absent only past
/// [`HASHED_TEXT_LIMIT`], and earlier batches' hashes are not checked; and
/// no frame is of another kind or a second `journal` frame, and no `intent`
/// frame carries a protected conflict's mark, which only a record holds. A
/// breach of any is [`Judgement::ContentDamage`].
pub(crate) fn judge(bytes: &[u8], record: Option<&RecordView<'_>>) -> Judgement {
    let walk = journal_frames::walk(bytes);
    let owned = record.and_then(|record| Some((record, owner(&walk.payloads, record)?)));
    let Some((record, base)) = owned else {
        return match walk.end {
            End::Damaged => Judgement::DamagedStray,
            End::Whole | End::Torn => Judgement::Void,
        };
    };
    let base = match base {
        Ok(base) => base,
        Err(reason) => return Judgement::ContentDamage(reason),
    };
    match replay(&walk.payloads[1..], record, base) {
        Ok(head) => Judgement::Replayed(Replayed {
            conflict_version: record.conflicted.then_some(head.version),
            text: head.text,
            version: head.version,
            batches: head.suffix.len(),
            suffix: head.suffix,
            bytes: walk.covered,
            damaged_after: walk.end == End::Damaged,
            intent: head.intent,
        }),
        Err(reason) => Judgement::ContentDamage(reason),
    }
}

/// The fields of a journal's first frame that say whose it is: its kind and
/// the id it names. Any other field is no part of that.
#[derive(Deserialize)]
struct Owner<'a> {
    #[serde(borrow)]
    k: Cow<'a, str>,
    #[serde(borrow)]
    id: Cow<'a, str>,
}

/// The `base` a `journal` frame names.
#[derive(Deserialize)]
struct Base {
    base: u64,
}

/// Whether the first of `payloads` makes the journal `record`'s, read from
/// its kind and the id it names alone: a `journal` frame naming the id
/// `record` names. None where the journal is not the record's; for the
/// record's, the `base` its first frame names, or, where that is missing
/// or invalid, why its header is invalid.
fn owner(payloads: &[&[u8]], record: &RecordView<'_>) -> Option<Result<u64, String>> {
    let id = record.journal?;
    let first = payloads.first()?;
    let owner: Owner<'_> = serde_json::from_slice(first).ok()?;
    if owner.k != "journal" || owner.id != id {
        return None;
    }
    Some(
        serde_json::from_slice::<Base>(first)
            .map(|header| header.base)
            .map_err(|error| format!("the journal's header is invalid: {error}")),
    )
}

/// The head a replay leaves.
struct Head {
    text: Effect,
    version: u64,
    suffix: Vec<Batch>,
    intent: Option<Intent>,
}

/// Replay `frames`, the frames after the `journal` frame whose `base` is
/// given, over `record`'s text, or the rule the first breach breaks.
fn replay(frames: &[&[u8]], record: &RecordView<'_>, base: u64) -> Result<Head, String> {
    if base != record.version {
        return Err(format!(
            "the journal is based on version {base} and its record is at version {}",
            record.version
        ));
    }
    let mut text = Effect::Unchanged;
    let mut version = record.version;
    let mut suffix = Vec::new();
    // The last batch's hash, and the last intent or cancel; `None` where the
    // journal has none.
    let mut last_hash: Option<Option<String>> = None;
    let mut intent: Option<Option<Intent>> = None;
    // Whether the intent that stands so far, a frame's or else the record's,
    // carries a guard. A guard is a veto on publishing without a judgment,
    // or the mark of a protected conflict: a `cancel` or an ordinary intent
    // written after it by a flush that knew nothing of it must not end it.
    let guarded = |standing: &Option<Option<Intent>>| {
        let standing = match standing {
            Some(last) => last.as_ref(),
            None => record.intent,
        };
        standing.is_some_and(|intent| intent.judged_upload.is_some())
    };
    for (at, frame) in frames.iter().enumerate() {
        // Frames are counted from one, the `journal` frame being the first.
        let n = at + 2;
        let payload: Payload<'_> = serde_json::from_slice(frame)
            .map_err(|error| format!("frame {n} is not a journal payload: {error}"))?;
        match payload {
            Payload::Journal { .. } => return Err(format!("frame {n} is a second journal frame")),
            Payload::Batch {
                base,
                updates,
                sighting,
                sha256,
            } => {
                let (updates, sequences): (Vec<_>, Vec<_>) = updates
                    .into_iter()
                    .map(|e| (e.update.into_owned(), e.seq))
                    .unzip();
                if base != version {
                    return Err(format!(
                        "the batch in frame {n} is based on version {base} and the text is at version {version}"
                    ));
                }
                if updates.is_empty() {
                    return Err(format!("the batch in frame {n} holds no update"));
                }
                if version.checked_add(updates.len() as u64).is_none() {
                    return Err(format!("the batch in frame {n} overflows the version"));
                }
                let (current, len16) = match &text {
                    Effect::Unchanged => (record.text, record.len16),
                    Effect::Changed(applied) => (applied.text.as_str(), applied.len16),
                };
                let advanced = advance(
                    current,
                    len16,
                    version,
                    &updates,
                    record.write_budget,
                    || true,
                )
                .map_err(|error| format!("the batch in frame {n} does not apply: {error}"))?
                .ok_or_else(|| format!("the batch in frame {n} was not folded"))?;
                if let Effect::Changed(applied) = advanced.text {
                    text = Effect::Changed(applied);
                }
                version = advanced.version;
                let hash = lineage::text_hash(match &text {
                    Effect::Unchanged => record.text,
                    Effect::Changed(applied) => &applied.text,
                });
                suffix.push(Batch {
                    updates,
                    sequences,
                    hash,
                    sighting,
                });
                last_hash = Some(sha256);
            }
            Payload::Intent(found) => {
                if found.is_held() {
                    return Err(format!(
                        "the intent in frame {n} carries a conflict's mark, which only a record holds"
                    ));
                }
                if found.is_pending() || !guarded(&intent) {
                    intent = Some(Some(found));
                }
            }
            Payload::Cancel { .. } => {
                if !guarded(&intent) {
                    intent = Some(None);
                }
            }
        }
    }
    if let Some(hash) = last_hash {
        let replayed = match &text {
            Effect::Unchanged => record.text,
            Effect::Changed(applied) => applied.text.as_str(),
        };
        match hash {
            Some(hash) if hash != sha256_hex(replayed.as_bytes()) => {
                return Err("the last batch's sha256 is not the replayed text's".into());
            }
            None if replayed.len() <= HASHED_TEXT_LIMIT => {
                return Err(format!(
                    "the last batch carries no sha256 and the replayed text is within {HASHED_TEXT_LIMIT} bytes"
                ));
            }
            _ => {}
        }
    }
    Ok(Head {
        text,
        version,
        suffix,
        intent: intent.unwrap_or_else(|| record.intent.cloned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_gate::doc_sessions::changes::{
        replace_diff, take_walk_counts, utf16_len, Section,
    };
    use crate::path_gate::doc_sessions::{DOC_LOG_MAX_BYTES, DOC_LOG_MAX_UPDATES};
    use chan_workspace::journal_frames::{walk, MAGIC};
    use chan_workspace::TEXT_WRITE_LIMIT;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn edit(client: &str, old: &str, new: &str) -> UpdateJson {
        UpdateJson {
            client_id: client.into(),
            changes: replace_diff(old, new),
        }
    }

    fn retain_all(text: &str) -> UpdateJson {
        UpdateJson {
            client_id: "keep".into(),
            changes: changes::ChangeSetJson {
                sections: vec![Section::Retain(utf16_len(text))],
            },
        }
    }

    fn record<'a>(journal: Option<&'a str>, version: u64, text: &'a str) -> RecordView<'a> {
        RecordView {
            journal,
            version,
            text,
            len16: utf16_len(text),
            write_budget: TEXT_WRITE_LIMIT,
            conflicted: false,
            intent: None,
        }
    }

    /// A journal named `id` over `text` at `version`, one batch of one
    /// update for each of `texts`, the text that batch makes: its bytes and
    /// where each frame starts, the `journal` frame first and the file's
    /// length last.
    fn journal_over(id: &str, version: u64, text: &str, texts: &[&str]) -> (Vec<u8>, Vec<usize>) {
        let mut bytes = start(id, version).expect("start");
        let mut starts = vec![MAGIC.len()];
        let mut previous = text;
        for (n, next) in texts.iter().enumerate() {
            starts.push(bytes.len());
            let update = edit(&format!("peer{n}"), previous, next);
            let base = version + n as u64;
            bytes.extend(batch_frame(base, &[update], next).expect("batch"));
            previous = next;
        }
        starts.push(bytes.len());
        (bytes, starts)
    }

    fn frame_of(payload: &Payload<'_>) -> Vec<u8> {
        encode(payload).expect("encode")
    }

    fn replayed(judgement: Judgement) -> Replayed {
        match judgement {
            Judgement::Replayed(replayed) => replayed,
            other => panic!("not replayed: {other:?}"),
        }
    }

    fn damage(judgement: Judgement) -> String {
        match judgement {
            Judgement::ContentDamage(reason) => reason,
            other => panic!("not content damage: {other:?}"),
        }
    }

    fn changed(replayed: &Replayed) -> &str {
        match &replayed.text {
            Effect::Changed(applied) => {
                assert_eq!(applied.len16, utf16_len(&applied.text));
                &applied.text
            }
            Effect::Unchanged => panic!("replayed text is unchanged"),
        }
    }

    const TEXTS: [&str; 3] = ["one\n", "one\ntwo\n", "one\ntwo\nthree\n"];

    #[test]
    fn the_journal_bounds_are_the_update_logs() {
        assert_eq!(FILE_LIMIT, DOC_LOG_MAX_BYTES);
        assert_eq!(BATCH_LIMIT, DOC_LOG_MAX_UPDATES);
    }

    #[test]
    fn a_journal_cut_inside_its_last_frame_replays_the_batches_before_it() {
        let (bytes, starts) = journal_over(ID, 4, "", &TEXTS);
        let view = record(Some(ID), 4, "");
        let whole = replayed(judge(&bytes, Some(&view)));
        assert_eq!(changed(&whole), TEXTS[2]);
        assert_eq!((whole.version, whole.batches), (7, 3));
        assert_eq!(whole.bytes, bytes.len());

        let last = starts[3];
        for cut in last + 1..bytes.len() {
            let torn = replayed(judge(&bytes[..cut], Some(&view)));
            assert_eq!(changed(&torn), TEXTS[1], "cut at {cut}");
            assert_eq!((torn.version, torn.batches), (6, 2), "cut at {cut}");
            assert_eq!(torn.bytes, last, "cut at {cut}");
            assert!(!torn.damaged_after, "cut at {cut}");
        }
    }

    #[test]
    fn a_changed_byte_in_the_last_batch_that_still_applies_is_not_replayed() {
        let (mut bytes, starts) = journal_over(ID, 0, "", &TEXTS);
        let last = starts[3];
        let at = last
            + bytes[last..]
                .windows(5)
                .position(|w| w == b"peer2")
                .expect("id")
            + 4;
        bytes[at] = b'7';

        // The changed payload still parses as a batch that applies at the
        // running version and makes the text its hash names.
        let changed_payload = &bytes[last + 12..];
        let Ok(Payload::Batch {
            base,
            updates,
            sha256,
            ..
        }) = serde_json::from_slice::<Payload<'_>>(changed_payload)
        else {
            panic!("the changed payload is no batch");
        };
        let updates: Vec<_> = updates.into_iter().map(|e| e.update.into_owned()).collect();
        assert_eq!(updates[0].client_id, "peer7");
        let advanced = advance(
            TEXTS[1],
            utf16_len(TEXTS[1]),
            base,
            &updates,
            TEXT_WRITE_LIMIT,
            || true,
        )
        .expect("the changed batch applies")
        .expect("a fold that always goes on is answered");
        assert_eq!(advanced.version, 3);
        assert_eq!(sha256, Some(sha256_hex(TEXTS[2].as_bytes())));

        let torn = replayed(judge(&bytes, Some(&record(Some(ID), 0, ""))));
        assert_eq!(changed(&torn), TEXTS[1]);
        assert_eq!((torn.version, torn.batches), (2, 2));
        assert_eq!(torn.bytes, last);
        assert!(!torn.damaged_after);
    }

    #[test]
    fn a_journal_of_another_id_is_void() {
        let (bytes, _) = journal_over(OTHER, 4, "", &TEXTS);
        assert_eq!(
            judge(&bytes, Some(&record(Some(ID), 4, ""))),
            Judgement::Void
        );
    }

    #[test]
    fn a_failing_frame_before_one_that_verifies_replays_up_to_it_and_tells_of_damage() {
        let (mut bytes, starts) = journal_over(ID, 0, "", &TEXTS);
        bytes[starts[2] + 14] ^= 0x01;
        let read = replayed(judge(&bytes, Some(&record(Some(ID), 0, ""))));
        assert_eq!(changed(&read), TEXTS[0]);
        assert_eq!((read.version, read.batches), (1, 1));
        assert_eq!(read.bytes, starts[2]);
        assert!(read.damaged_after);
    }

    #[test]
    fn a_batch_off_the_running_version_is_content_damage() {
        for base in [0, 2, 9] {
            let mut bytes = start(ID, 0).expect("start");
            bytes.extend(batch_frame(0, &[edit("a", "", "x")], "x").expect("batch"));
            bytes.extend(batch_frame(base, &[edit("a", "x", "xy")], "xy").expect("batch"));
            let reason = damage(judge(&bytes, Some(&record(Some(ID), 0, ""))));
            assert!(reason.contains("based on version"), "{reason}");
        }
    }

    #[test]
    fn an_unknown_kind_a_second_journal_frame_or_no_json_is_content_damage() {
        let view = record(Some(ID), 0, "");
        let unknown = journal_frames::frame(br#"{"k":"later","version":1}"#).expect("frame");
        let second = start(ID, 0).expect("start")[MAGIC.len()..].to_vec();
        let not_json = journal_frames::frame(b"\xffnot json").expect("frame");
        for frame in [unknown, second, not_json] {
            let mut bytes = start(ID, 0).expect("start");
            bytes.extend(batch_frame(0, &[edit("a", "", "x")], "x").expect("batch"));
            bytes.extend(frame);
            damage(judge(&bytes, Some(&view)));
        }
    }

    #[test]
    fn a_batch_with_no_updates_is_content_damage() {
        assert!(matches!(
            batch_frame(0, &[], "x"),
            Err(FrameRefused::EmptyBatch)
        ));
        let mut bytes = start(ID, 3).expect("start");
        bytes.extend(frame_of(&Payload::Batch {
            base: 3,
            updates: Vec::new(),
            sighting: Sighting::default(),
            sha256: Some(sha256_hex(b"x")),
        }));
        let reason = damage(judge(&bytes, Some(&record(Some(ID), 3, "x"))));
        assert!(reason.contains("no update"), "{reason}");
    }

    #[test]
    fn the_last_batch_carries_the_replayed_texts_sha256_within_the_hashed_limit() {
        let view = record(Some(ID), 0, "");
        let unhashed = |base: u64, update: UpdateJson| {
            frame_of(&Payload::Batch {
                base,
                updates: vec![Entry {
                    update: Cow::Owned(update),
                    seq: None,
                }],
                sighting: Sighting::default(),
                sha256: None,
            })
        };

        let mut bytes = start(ID, 0).expect("start");
        bytes.extend(unhashed(0, edit("a", "", "x")));
        let reason = damage(judge(&bytes, Some(&view)));
        assert!(reason.contains("no sha256"), "{reason}");

        // An earlier batch's hash, or its absence, is not checked.
        let mut bytes = start(ID, 0).expect("start");
        bytes.extend(unhashed(0, edit("a", "", "x")));
        bytes.extend(frame_of(&Payload::Batch {
            base: 1,
            updates: vec![Entry {
                update: Cow::Owned(edit("a", "x", "xy")),
                seq: None,
            }],
            sighting: Sighting::default(),
            sha256: Some(sha256_hex(b"not the text")),
        }));
        bytes.extend(batch_frame(2, &[edit("a", "xy", "xyz")], "xyz").expect("batch"));
        assert_eq!(changed(&replayed(judge(&bytes, Some(&view)))), "xyz");

        let mut bytes = start(ID, 0).expect("start");
        bytes.extend(frame_of(&Payload::Batch {
            base: 0,
            updates: vec![Entry {
                update: Cow::Owned(edit("a", "", "x")),
                seq: None,
            }],
            sighting: Sighting::default(),
            sha256: Some(sha256_hex(b"y")),
        }));
        let reason = damage(judge(&bytes, Some(&view)));
        assert!(reason.contains("not the replayed text's"), "{reason}");

        let large = "a".repeat(HASHED_TEXT_LIMIT);
        let mut view = record(Some(ID), 0, &large);
        view.write_budget = 2 * TEXT_WRITE_LIMIT;
        let longer = format!("{large}b");
        let mut bytes = start(ID, 0).expect("start");
        bytes.extend(batch_frame(0, &[edit("a", &large, &longer)], &longer).expect("batch"));
        assert_eq!(changed(&replayed(judge(&bytes, Some(&view)))), longer);
    }

    #[test]
    fn a_batch_that_does_not_apply_is_content_damage() {
        let mut bytes = start(ID, 0).expect("start");
        bytes.extend(batch_frame(0, &[edit("a", "abc", "abd")], "abd").expect("batch"));
        let reason = damage(judge(&bytes, Some(&record(Some(ID), 0, "ab"))));
        assert!(reason.contains("does not apply"), "{reason}");
    }

    #[test]
    fn a_journal_alone_is_void_whatever_its_payloads_say() {
        let (whole, _) = journal_over(ID, 0, "", &TEXTS);
        let mut unknown = MAGIC.to_vec();
        unknown.extend(journal_frames::frame(br#"{"k":"later"}"#).expect("frame"));
        unknown.extend(batch_frame(0, &[edit("a", "", "x")], "x").expect("batch"));
        let mut not_json = MAGIC.to_vec();
        not_json.extend(journal_frames::frame(b"not json").expect("frame"));
        let mut intent = start(ID, 0).expect("start");
        intent.extend(intent_frame(&Intent::of(1, "x")).expect("intent"));
        for bytes in [whole, unknown, not_json, intent, MAGIC.to_vec(), Vec::new()] {
            assert_eq!(judge(&bytes, None), Judgement::Void);
        }
    }

    #[test]
    fn a_journal_of_another_id_is_void_even_where_its_batch_is_based_on_the_record() {
        let (bytes, _) = journal_over(OTHER, 5, "", &TEXTS[..1]);
        let view = record(Some(ID), 5, "");
        assert_eq!(judge(&bytes, Some(&view)), Judgement::Void);

        // Another id's journal holding an intent leaves the record's alone.
        let mut bytes = start(OTHER, 5).expect("start");
        bytes.extend(intent_frame(&Intent::of(6, "x")).expect("intent"));
        assert_eq!(judge(&bytes, Some(&view)), Judgement::Void);
    }

    #[test]
    fn a_damaged_journal_of_another_id_is_a_stray_and_never_replayed() {
        let (mut bytes, starts) = journal_over(OTHER, 5, "", &TEXTS);
        bytes[starts[2] + 14] ^= 0x01;
        let view = record(Some(ID), 5, "");
        assert_eq!(judge(&bytes, Some(&view)), Judgement::DamagedStray);
        assert_eq!(judge(&bytes, None), Judgement::DamagedStray);
        assert_eq!(judge(b"NOPE", Some(&view)), Judgement::DamagedStray);
    }

    /// Whose a journal is reads its first frame's kind and id alone: a
    /// `journal` frame naming the record's id whose `base` is invalid or
    /// missing is content damage, its reason saying the header is invalid.
    /// One naming another id, and any journal alone, stay void whatever
    /// their other fields.
    #[test]
    fn a_header_of_the_records_id_whose_other_fields_are_invalid_is_content_damage() {
        let view = record(Some(ID), 2, "");
        let headed = |header: &str| {
            let mut bytes = MAGIC.to_vec();
            bytes.extend(journal_frames::frame(header.as_bytes()).expect("frame"));
            bytes.extend(batch_frame(2, &[edit("a", "", "x")], "x").expect("batch"));
            bytes
        };
        for header in [
            format!(r#"{{"k":"journal","id":"{ID}","base":"bad"}}"#),
            format!(r#"{{"k":"journal","id":"{ID}"}}"#),
        ] {
            let reason = damage(judge(&headed(&header), Some(&view)));
            assert!(reason.contains("header is invalid"), "{header}: {reason}");
            assert_eq!(judge(&headed(&header), None), Judgement::Void, "{header}");
        }
        let other = headed(&format!(r#"{{"k":"journal","id":"{OTHER}","base":"bad"}}"#));
        assert_eq!(judge(&other, Some(&view)), Judgement::Void);
    }

    #[test]
    fn a_journal_based_off_the_records_version_is_content_damage() {
        let (bytes, _) = journal_over(ID, 4, "", &TEXTS);
        let reason = damage(judge(&bytes, Some(&record(Some(ID), 5, ""))));
        assert!(reason.contains("based on version 4"), "{reason}");
    }

    #[test]
    fn a_record_that_names_no_journal_voids_the_one_beside_it() {
        let (bytes, _) = journal_over(ID, 4, "", &TEXTS);
        assert_eq!(judge(&bytes, Some(&record(None, 4, ""))), Judgement::Void);
    }

    #[test]
    fn a_small_batch_over_a_text_past_the_fixed_limit_replays_under_the_records_budget() {
        let big = "b".repeat(3 * 1024 * 1024);
        let after = format!("x{big}");
        let mut view = record(Some(ID), 2, &big);
        view.write_budget = 4 * 1024 * 1024;
        let mut bytes = start(ID, 2).expect("start");
        bytes.extend(batch_frame(2, &[edit("a", &big, &after)], &after).expect("batch"));
        let read = replayed(judge(&bytes, Some(&view)));
        assert!(changed(&read) == after);
        assert_eq!((read.version, read.batches), (3, 1));
    }

    #[test]
    fn a_conflicted_record_replays_to_the_heads_version_and_its_conflict_follows() {
        let mut view = record(Some(ID), 7, "base\n");
        view.conflicted = true;
        let first = [edit("a", "base\n", "base\none\n")];
        let second = [
            edit("a", "base\none\n", "base\none\ntwo\n"),
            edit("b", "base\none\ntwo\n", "base\none\ntwo\nthree\n"),
        ];
        let mut bytes = start(ID, 7).expect("start");
        bytes.extend(batch_frame(7, &first, "base\none\n").expect("batch"));
        bytes.extend(batch_frame(8, &second, "base\none\ntwo\nthree\n").expect("batch"));

        let read = replayed(judge(&bytes, Some(&view)));
        assert_eq!(changed(&read), "base\none\ntwo\nthree\n");
        assert_eq!(read.version, 10);
        assert_eq!(read.conflict_version, Some(10));

        let once = advance(view.text, view.len16, 7, &first, view.write_budget, || true)
            .expect("advance")
            .expect("a fold that always goes on is answered");
        let Effect::Changed(applied) = once.text else {
            panic!("the first batch changes the text");
        };
        let twice = advance(
            &applied.text,
            applied.len16,
            once.version,
            &second,
            view.write_budget,
            || true,
        )
        .expect("advance")
        .expect("a fold that always goes on is answered");
        assert_eq!((once.version, twice.version), (8, read.version));

        view.conflicted = false;
        assert_eq!(replayed(judge(&bytes, Some(&view))).conflict_version, None);
    }

    #[test]
    fn whole_document_retains_replay_unchanged_without_walking_the_text() {
        let big = "w".repeat(3 * 1024 * 1024);
        let mut view = record(Some(ID), 0, &big);
        view.write_budget = 4 * 1024 * 1024;
        let mut bytes = start(ID, 0).expect("start");
        for base in [0, 2, 4] {
            bytes.extend(
                batch_frame(base, &[retain_all(&big), retain_all(&big)], &big).expect("batch"),
            );
        }
        take_walk_counts();
        let read = replayed(judge(&bytes, Some(&view)));
        assert_eq!(take_walk_counts(), changes::WalkCounts::default());
        assert_eq!(read.text, Effect::Unchanged);
        assert_eq!((read.version, read.batches), (6, 3));

        // The counters see a batch that changes the text.
        let after = format!("{big}!");
        bytes.extend(batch_frame(6, &[edit("a", &big, &after)], &after).expect("batch"));
        take_walk_counts();
        assert!(changed(&replayed(judge(&bytes, Some(&view)))) == after);
        assert!(take_walk_counts().allocations > 0);
    }

    #[test]
    fn a_retain_that_ends_inside_a_surrogate_pair_is_content_damage() {
        let text = "a\u{1F600}b";
        let split = UpdateJson {
            client_id: "a".into(),
            changes: changes::ChangeSetJson {
                sections: vec![
                    Section::Retain(2),
                    Section::Edit {
                        del: 0,
                        lines: vec!["x".into()],
                    },
                    Section::Retain(2),
                ],
            },
        };
        let mut bytes = start(ID, 0).expect("start");
        bytes.extend(frame_of(&Payload::Batch {
            base: 0,
            updates: vec![Entry {
                update: Cow::Owned(split),
                seq: None,
            }],
            sighting: Sighting::default(),
            sha256: Some(sha256_hex(text.as_bytes())),
        }));
        let reason = damage(judge(&bytes, Some(&record(Some(ID), 0, text))));
        assert!(reason.contains("surrogate"), "{reason}");
    }

    #[test]
    fn the_outstanding_intent_is_the_journals_last_intent_or_cancel_else_the_records() {
        let held = Intent::of(1, "held");
        let mut view = record(Some(ID), 0, "");
        view.intent = Some(&held);
        let first = Intent::of(2, "first");
        let second = Intent::of(3, "second");

        let mut cancelled = start(ID, 0).expect("start");
        cancelled.extend(intent_frame(&first).expect("intent"));
        cancelled.extend(cancel_frame(2).expect("cancel"));
        assert_eq!(replayed(judge(&cancelled, Some(&view))).intent, None);

        let mut reopened = start(ID, 0).expect("start");
        reopened.extend(cancel_frame(1).expect("cancel"));
        reopened.extend(intent_frame(&second).expect("intent"));
        assert_eq!(replayed(judge(&reopened, Some(&view))).intent, Some(second));

        let (neither, _) = journal_over(ID, 0, "", &TEXTS);
        assert_eq!(replayed(judge(&neither, Some(&view))).intent, Some(held));
    }

    /// A guarded intent on record stands over a `cancel` frame and over an
    /// `intent` frame that carries no guard, whichever comes last; a guarded
    /// `intent` frame stands over those that follow it too, and takes the
    /// place of a pending one before it. An `intent` frame that carries a
    /// protected conflict's mark is content damage.
    #[test]
    fn a_guarded_intent_stands_over_a_later_cancel_and_unguarded_intent_frame() {
        let plain = Intent::of(2, "plain");
        for guard in [Intent::pending(1, "guarded"), Intent::held(0, "")] {
            let mut view = record(Some(ID), 0, "");
            view.conflicted = guard.is_held();
            view.intent = Some(&guard);

            let mut cancelled = start(ID, 0).expect("start");
            cancelled.extend(cancel_frame(1).expect("cancel"));
            assert_eq!(
                replayed(judge(&cancelled, Some(&view))).intent,
                Some(guard.clone()),
                "{guard:?}: a cancel frame"
            );

            let mut overwritten = start(ID, 0).expect("start");
            overwritten.extend(intent_frame(&plain).expect("intent"));
            assert_eq!(
                replayed(judge(&overwritten, Some(&view))).intent,
                Some(guard.clone()),
                "{guard:?}: an unguarded intent frame"
            );

            let mut both = start(ID, 0).expect("start");
            both.extend(intent_frame(&plain).expect("intent"));
            both.extend(cancel_frame(2).expect("cancel"));
            assert_eq!(
                replayed(judge(&both, Some(&view))).intent,
                Some(guard.clone()),
                "{guard:?}: an unguarded intent frame, then its cancel"
            );
        }

        // A frame's own guard stands as a record's does, over a record with
        // no intent and over a pending one before it.
        let first = Intent::pending(1, "first");
        let second = Intent::pending(2, "second");
        let mut framed = start(ID, 0).expect("start");
        framed.extend(intent_frame(&first).expect("intent"));
        framed.extend(cancel_frame(1).expect("cancel"));
        framed.extend(intent_frame(&plain).expect("intent"));
        let view = record(Some(ID), 0, "");
        assert_eq!(
            replayed(judge(&framed, Some(&view))).intent,
            Some(first.clone())
        );
        framed.extend(intent_frame(&second).expect("intent"));
        assert_eq!(replayed(judge(&framed, Some(&view))).intent, Some(second));

        let mut marked = start(ID, 0).expect("start");
        marked.extend(intent_frame(&Intent::held(0, "")).expect("intent"));
        let reason = damage(judge(&marked, Some(&view)));
        assert!(reason.contains("conflict's mark"), "{reason}");
    }

    /// An ordinary intent is written with no `judged_upload` field, in a
    /// frame and in what a record carries. A guarded one spells its guard
    /// `pending` or `held`, and a value this reader does not know is
    /// refused, never read as no guard.
    #[test]
    fn an_intents_guard_is_spelled_pending_or_held_and_omitted_without_one() {
        let plain = Intent::of(1, "hello");
        assert_eq!(
            serde_json::to_value(&plain).expect("json"),
            serde_json::json!({"version": 1, "len": 5, "sha256": plain.sha256})
        );
        assert_eq!(
            serde_json::to_value(Intent::pending(1, "hello")).expect("json"),
            serde_json::json!({
                "version": 1, "len": 5, "sha256": plain.sha256, "judged_upload": "pending"
            })
        );
        assert_eq!(
            serde_json::to_value(Intent::held(1, "hello")).expect("json"),
            serde_json::json!({
                "version": 1, "len": 5, "sha256": plain.sha256, "judged_upload": "held"
            })
        );
        let read = |guard: &str| {
            serde_json::from_value::<Intent>(serde_json::json!({
                "version": 1, "len": 5, "sha256": plain.sha256, "judged_upload": guard
            }))
        };
        assert_eq!(
            read("pending").expect("pending"),
            Intent::pending(1, "hello")
        );
        assert_eq!(read("held").expect("held"), Intent::held(1, "hello"));
        assert!(read("other").is_err(), "an unknown guard is refused");
        assert!(Intent::held(1, "hello").names(1, "hello"));
        assert!(!Intent::held(1, "hello").names(2, "hello"));
        assert!(!Intent::held(1, "hello").names(1, "hellO"));
    }

    #[test]
    fn written_frames_round_trip_through_the_judge() {
        let id = new_id();
        assert_eq!(id.len(), 32);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_ne!(id, new_id());

        let intent = Intent::of(1, "hello");
        assert_eq!(intent.len, 5);
        let update = edit("a", "", "hello");
        let mut bytes = start(&id, 0).expect("start");
        bytes.extend(batch_frame(0, std::slice::from_ref(&update), "hello").expect("batch"));
        bytes.extend(intent_frame(&intent).expect("intent"));
        bytes.extend(cancel_frame(1).expect("cancel"));
        bytes.extend(intent_frame(&intent).expect("intent"));
        let read = walk(&bytes);
        assert_eq!((read.payloads.len(), read.end), (5, End::Whole));
        let payload: serde_json::Value = serde_json::from_slice(read.payloads[0]).expect("json");
        assert_eq!(
            payload,
            serde_json::json!({"k": "journal", "id": id, "base": 0})
        );
        let payload: serde_json::Value = serde_json::from_slice(read.payloads[1]).expect("json");
        assert_eq!(
            payload,
            serde_json::json!({
                "k": "batch",
                "base": 0,
                "updates": [{"clientID": "a", "changes": update.changes}],
                "sha256": sha256_hex(b"hello"),
            })
        );
        let payload: serde_json::Value = serde_json::from_slice(read.payloads[3]).expect("json");
        assert_eq!(payload, serde_json::json!({"k": "cancel", "version": 1}));
        let payload: serde_json::Value = serde_json::from_slice(read.payloads[2]).expect("json");
        assert_eq!(
            payload,
            serde_json::json!({"k": "intent", "version": 1, "len": 5, "sha256": intent.sha256})
        );

        let replay = replayed(judge(&bytes, Some(&record(Some(&id), 0, ""))));
        assert_eq!(changed(&replay), "hello");
        assert_eq!((replay.version, replay.batches), (1, 1));
        assert_eq!(replay.bytes, bytes.len());
        assert!(!replay.damaged_after);
        assert_eq!(replay.intent, Some(intent));
    }

    #[test]
    fn a_batch_hashes_its_text_up_to_the_hashed_limit_and_not_past_it() {
        let hashed = |text: &str| {
            let mut bytes = MAGIC.to_vec();
            bytes.extend(batch_frame(0, &[retain_all(text)], text).expect("batch"));
            let read = walk(&bytes);
            match serde_json::from_slice::<Payload<'_>>(read.payloads[0]).expect("payload") {
                Payload::Batch { sha256, .. } => sha256,
                other => panic!("not a batch: {other:?}"),
            }
        };
        let at = "h".repeat(HASHED_TEXT_LIMIT);
        assert_eq!(hashed(&at), Some(sha256_hex(at.as_bytes())));
        assert_eq!(hashed(&format!("{at}h")), None);
    }

    #[test]
    fn a_frame_fits_within_the_byte_and_batch_bounds() {
        assert!(fits(FILE_LIMIT - 100, 0, 100));
        assert!(!fits(FILE_LIMIT - 100, 0, 101));
        assert!(fits(64, BATCH_LIMIT - 1, 100));
        assert!(!fits(64, BATCH_LIMIT, 100));
        assert!(!fits(usize::MAX, 0, 1));
    }
}

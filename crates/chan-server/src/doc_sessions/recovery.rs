//! Durable document/scene authority metadata.
//!
//! A session owns one bounded JSON record under the `v1/` tree of the
//! workspace's editor-session store, which lives in the workspace's sidecar
//! directory in the chan home and not in the workspace's own tree
//! ([`Workspace::editor_sessions`]). Records use the store's chunk-fed
//! atomic writer, so a crash exposes either the previous complete record or
//! the next one, never a partial JSON file. The matching reader is the
//! store's bounded reader and refuses records above
//! [`RECOVERY_RECORD_LIMIT`].
//!
//! A record exists only while its session holds text the file lacks: a
//! session that turns clean or removed removes its record, and every open of
//! the workspace lists the records a previous process left ([`list`]), loads
//! the dirty and conflicted ones and sweeps the rest. A record is serialized
//! once, through the atomic writer, under [`record_budget`]: one that would
//! not fit is not written. A document's record that would have replaced it
//! stays ([`store_reported`]), since a journal beside it may extend it; a
//! drawing's is removed, so no older drawing stays behind as if it were the
//! session's.
//!
//! A document's record may have a journal beside it, the batches accepted
//! since it was written; the two are its pair, read and judged together
//! ([`read_pair_in`]), and a journal goes only after its record is replaced
//! or removed.
//!
//! A record this reader cannot use, by what it holds, is never removed or
//! written over: the first open, attach or scan that meets it sets it
//! aside, under `unusable/` in the same store ([`set_aside`]), a drawing's
//! by a move and a document's, with its journal, by verified copies made
//! before either leaves its name, where it stays
//! until the person removes it, and until then every wipe of the store
//! refuses ([`unsettled`], and the store's own guard,
//! [`refuse_over_unsaved_text`](chan_workspace::sidecar_store::refuse_over_unsaved_text)).
//! A record a read fails on for an I/O error is not judged: it stays where it
//! is for a later read ([`Stored::Unreadable`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use std::borrow::Cow;

use chan_workspace::journal_frames::{self, End, FILE_LIMIT};
use chan_workspace::sidecar_store::{
    AppendHandle, CopyAside, Outcome, StrictRead, RECOVERY_RECORDS, RECOVERY_SET_ASIDE,
};
use chan_workspace::{
    AtomicWriteKind, AtomicWriteSink, ChanError, RecoveredDraft, RecoveredPayload, SidecarStore,
    Workspace, WorkspacePath,
};
use serde::{Deserialize, Serialize};

use super::changes::utf16_len;
use super::journal::{self, Intent, JudgedUpload, Judgement, RecordView, Replayed};
use super::lineage;
use crate::path_gate::collab_sessions::{DraftCause, RecoveryNotice};

const RECOVERY_FORMAT: u8 = 1;

/// Largest editor-session recovery record this reader will accept.
///
/// This deliberately does NOT track the workspace transfer ceiling, and the
/// two being equal today is coincidence rather than duplication. A recovery
/// record is read whole into memory on the editor-open path, so its bound is
/// an allocation bound; the transfer ceiling governs streamed writes and is
/// configured in the tens of gigabytes. Pointing this at the transfer ceiling
/// would turn a corrupt or hostile record into a multi-gigabyte allocation the
/// moment a user opens a file. Do not unify the two constants.
///
/// It is the workspace's own record limit, which also bounds what the
/// editor-session store writes to one file and what a look reads, so that a
/// record this reader accepts is one the store publishes and the text it
/// holds is one a look reads, whatever the transfer ceiling is.
const RECOVERY_RECORD_LIMIT: u64 = chan_workspace::workspace::RECOVERY_RECORD_LIMIT;

/// Slack over the two escaped copies of the text a record carries: the
/// field names, the numbers and the conflict's ids.
const RECORD_SLACK: u64 = 64 * 1024;

/// The largest record a session with `write_budget` may write: two copies of
/// the text (the authority and the baseline) at JSON's worst escaping, six
/// bytes for each control character, plus slack, and never more than the
/// reader accepts. Any text within the budget fits until the budget passes
/// about 4 MiB, where the reader's limit takes over.
pub(crate) fn record_budget(write_budget: u64) -> u64 {
    write_budget
        .saturating_mul(12)
        .saturating_add(RECORD_SLACK)
        .min(RECOVERY_RECORD_LIMIT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecoveryKind {
    Document,
    Scene,
}

impl RecoveryKind {
    fn directory(self) -> &'static str {
        match self {
            Self::Document => "documents",
            Self::Scene => "scenes",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryBaseline {
    pub content: String,
    pub content_hash: u64,
    pub mtime_ns: Option<i64>,
    pub authority_version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryConflict {
    pub id: String,
    pub baseline_version: u64,
    pub disk_version: u64,
    pub authority_version: u64,
    pub disk_mtime_ns: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum RecoveryState {
    Clean,
    Dirty,
    Conflicted { conflict: RecoveryConflict },
    Removed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryRecord {
    format: u8,
    pub kind: RecoveryKind,
    pub path: String,
    #[serde(flatten)]
    pub authority: RecoveryAuthority,
    pub baseline: RecoveryBaseline,
    pub lifecycle: RecoveryState,
    /// The id of the one journal that may extend a document's record, 32
    /// lowercase hex digits, new at every write of the record. A record an
    /// older release wrote names none, and a drawing's never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<String>,
    /// The intent a flush of a document holds as the record is written
    /// ([`Intent`]); a drawing's record never carries one. An intent that
    /// carries a guard ([`JudgedUpload`]) is a judged publication's, in a
    /// record of unwritten text that names a journal, or the mark of a
    /// protected conflict, in a conflicted record whose authority it names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<Intent>,
}

/// The longest id a document conflict takes: `doc-` and a `u64`.
const WORST_CONFLICT_ID: &str = "doc-18446744073709551615";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryAuthority {
    #[serde(rename = "authority")]
    pub content: String,
    #[serde(rename = "authority_version")]
    pub version: u64,
    pub write_budget: u64,
    pub flushed_mtime_ns: Option<i64>,
}

/// The marker an older release wrote in place of a record that did not fit
/// its budget. It is read, as no record, and swept at the next open; nothing
/// writes one now.
#[derive(Debug, Serialize, Deserialize)]
struct SkippedRecovery {
    format: u8,
    kind: RecoveryKind,
    path: String,
    skipped: bool,
}

/// What an open-time load does with a dirty or conflicted record whose file
/// is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoneFiles {
    /// Keep its text as a draft, which the open tells of, and remove the
    /// record: every open the person is shown.
    Draft,
    /// Leave the record where it is: the load of an Everything reset, which
    /// would wipe a draft it made before anyone saw it, and refuses over the
    /// record instead.
    Leave,
}

/// What the store holds for one path, as the open-time loader sorts it.
pub(crate) enum Stored {
    Missing,
    Record(RecoveryRecord),
    /// An older release's marker for a record that did not fit.
    Skipped,
    /// A record this reader cannot use, by what it holds: it does not
    /// parse, is of another format or not its path's, is over the reader's
    /// limit, or is not a regular file. It is set aside ([`set_aside`]).
    Unusable(ChanError),
    /// A record the read failed on for an I/O error (a mode that refuses
    /// the read, no descriptor left, a mount that stopped answering):
    /// nothing says it cannot be used, so it is left where it is, and no
    /// session is built that could remove or write over it.
    Unreadable(ChanError),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StoredRecovery {
    Record(Box<RecoveryRecord>),
    Skipped(SkippedRecovery),
}

impl RecoveryRecord {
    pub fn new(
        kind: RecoveryKind,
        path: String,
        authority: RecoveryAuthority,
        baseline: RecoveryBaseline,
        lifecycle: RecoveryState,
    ) -> Self {
        Self {
            format: RECOVERY_FORMAT,
            kind,
            path,
            authority,
            baseline,
            lifecycle,
            journal: None,
            intent: None,
        }
    }

    /// This document's record naming `id` ([`journal::new_id`](super::journal::new_id))
    /// as the one journal that may extend it. Every write of a document's
    /// record names a new id, so a journal written beside an earlier record
    /// never extends this one.
    pub fn with_journal(mut self, id: String) -> Self {
        self.journal = Some(id);
        self
    }

    pub(super) fn validate_identity(
        &self,
        kind: RecoveryKind,
        path: &str,
    ) -> Result<(), ChanError> {
        if self.format != RECOVERY_FORMAT {
            return Err(ChanError::Io(format!(
                "unsupported editor-session recovery format {}",
                self.format
            )));
        }
        if self.kind != kind || self.path != path {
            return Err(ChanError::Io(
                "editor-session recovery identity does not match its path".into(),
            ));
        }
        match kind {
            RecoveryKind::Scene if self.journal.is_some() || self.intent.is_some() => {
                return Err(ChanError::Io(
                    "a drawing's editor-session recovery record carries a journal".into(),
                ));
            }
            RecoveryKind::Document
                if self.journal.as_deref().is_some_and(|id| !is_journal_id(id)) =>
            {
                return Err(ChanError::Io(
                    "editor-session recovery journal id is not 32 lowercase hex digits".into(),
                ));
            }
            _ => {}
        }
        if let Some(intent) = &self.intent {
            let conflicted = matches!(self.lifecycle, RecoveryState::Conflicted { .. });
            let unwritten = conflicted || matches!(self.lifecycle, RecoveryState::Dirty);
            match intent.judged_upload {
                None => {}
                Some(JudgedUpload::Pending) if unwritten && self.journal.is_some() => {}
                Some(JudgedUpload::Pending) => {
                    return Err(ChanError::Io(
                        "editor-session recovery carries a guarded intent in a record that holds \
                         no unwritten text or names no journal"
                            .into(),
                    ));
                }
                Some(JudgedUpload::Held)
                    if conflicted
                        && intent.names(self.authority.version, &self.authority.content) => {}
                Some(JudgedUpload::Held) => {
                    return Err(ChanError::Io(
                        "editor-session recovery carries a protected conflict's mark that does \
                         not name a conflicted record's authority"
                            .into(),
                    ));
                }
            }
        }
        if self.authority.content.len() as u64 > self.authority.write_budget {
            return Err(ChanError::Io(
                "editor-session recovery authority exceeds its write budget".into(),
            ));
        }
        // A document's baseline is judged with its line ends normalized, as
        // the loader settles it: chan writes none with a carriage return, and
        // one whose hash is of the raw bytes holds a carriage return the
        // loader's hash would not match.
        let baseline_hash = match kind {
            RecoveryKind::Document => {
                crate::disk_echo::content_hash(&super::normalize_lf(self.baseline.content.clone()))
            }
            RecoveryKind::Scene => crate::disk_echo::content_hash(&self.baseline.content),
        };
        if baseline_hash != self.baseline.content_hash {
            return Err(ChanError::Io(
                "editor-session recovery baseline hash mismatch".into(),
            ));
        }
        if self.baseline.authority_version > self.authority.version {
            return Err(ChanError::Io(
                "editor-session recovery baseline version is ahead of authority".into(),
            ));
        }
        if let RecoveryState::Conflicted { conflict } = &self.lifecycle {
            if conflict.baseline_version != self.baseline.content_hash
                || conflict.authority_version != self.authority.version
            {
                return Err(ChanError::Io(
                    "editor-session recovery conflict version mismatch".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Whether `id` is a journal id as [`journal::new_id`](super::journal::new_id)
/// mints one: 32 lowercase hex digits.
fn is_journal_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl SkippedRecovery {
    fn validate_identity(&self, kind: RecoveryKind, path: &str) -> Result<(), ChanError> {
        if self.format != RECOVERY_FORMAT || self.kind != kind || self.path != path || !self.skipped
        {
            return Err(ChanError::Io(
                "invalid editor-session skipped-recovery marker".into(),
            ));
        }
        Ok(())
    }
}

/// A record's path in the workspace's editor-session store.
pub(super) fn recovery_path(kind: RecoveryKind, path: &str) -> Result<String, ChanError> {
    chan_workspace::fs_ops::validate_rel(path)?;
    Ok(format!("{}/{}.json", records_dir(kind), path))
}

/// A document's journal's path in the store, beside its record.
pub(super) fn journal_path(path: &str) -> Result<String, ChanError> {
    chan_workspace::fs_ops::validate_rel(path)?;
    Ok(format!(
        "{}/{path}.journal",
        records_dir(RecoveryKind::Document)
    ))
}

/// The store directory of the records of `kind`.
fn records_dir(kind: RecoveryKind) -> String {
    format!("{RECOVERY_RECORDS}/{}", kind.directory())
}

/// The store directory the records of `kind` this reader cannot use, and
/// the journals set aside beside them or alone, are set aside in, each named
/// as in [`records_dir`], or with `~N` after its `.json` or `.journal` when
/// an earlier one holds that name; where that name is too long for the file
/// system, the same name in the numbered directory `<kind>~N/` beside it
/// ([`as_first_aside`]).
fn aside_dir(kind: RecoveryKind) -> String {
    format!("{RECOVERY_SET_ASIDE}/{}", kind.directory())
}

/// The workspace paths whose record or, for documents, journal is among the
/// store entries `records` listed under `dir`, the records directory of
/// `kind`: sorted, each once, so a journal with no record is visited.
fn listed_paths(kind: RecoveryKind, dir: &str, records: &[String]) -> Vec<String> {
    let mut paths: Vec<String> = records
        .iter()
        .filter_map(|rel| {
            recorded_path(dir, rel).or_else(|| match kind {
                RecoveryKind::Document => journaled_path(dir, rel),
                RecoveryKind::Scene => None,
            })
        })
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The workspace paths the records and unreadable parts of a recovery store
/// are for, as the store's guard names them relative to the store
/// ([`ChanError::UnsavedRecoveryText`]), each once: for a record or a
/// document's journal, set aside or not, read or not, the path it is for,
/// so a document whose record and journal are both held back is one path;
/// for another part, its directory with its trailing `/`, `./` for a whole
/// tree. An entry that spells none of them is named as it is.
pub(crate) fn held_paths(records: &[String], unreadable: &[String]) -> Vec<String> {
    let dirs: Vec<(String, bool)> = [RecoveryKind::Document, RecoveryKind::Scene]
        .into_iter()
        .flat_map(|kind| [(records_dir(kind), false), (aside_dir(kind), true)])
        .collect();
    let journals = records_dir(RecoveryKind::Document);
    let mut paths: Vec<String> = records
        .iter()
        .map(|rel| {
            dirs.iter()
                .find_map(|(dir, aside)| {
                    if *aside {
                        aside_path(dir, rel)
                    } else {
                        recorded_path(dir, rel)
                    }
                })
                .or_else(|| journaled_path(&journals, rel))
                .unwrap_or_else(|| rel.clone())
        })
        .chain(unreadable.iter().map(|part| {
            let first = as_first_aside(part);
            dirs.iter()
                .find(|(dir, _)| under(dir, &first))
                .map(|(dir, aside)| covered_path(dir, part, *aside))
                .unwrap_or_else(|| {
                    if part.ends_with('/') && part.matches('/').count() == 1 {
                        "./".to_string()
                    } else {
                        part.clone()
                    }
                })
        }))
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// The workspace path whose record the store entry `rel`, under `dir`, is,
/// when its name spells a record's.
pub(super) fn recorded_path(dir: &str, rel: &str) -> Option<String> {
    spelled_path(dir, rel, ".json")
}

/// The workspace path whose journal the store entry `rel`, under `dir`, is,
/// when its name spells a journal's.
pub(super) fn journaled_path(dir: &str, rel: &str) -> Option<String> {
    spelled_path(dir, rel, ".journal")
}

/// The workspace path the entry `rel` under `dir` is named for, as
/// `<path><suffix>`.
fn spelled_path(dir: &str, rel: &str, suffix: &str) -> Option<String> {
    let path = rel
        .strip_prefix(dir)?
        .strip_prefix('/')?
        .strip_suffix(suffix)?;
    chan_workspace::fs_ops::validate_rel(path)
        .is_ok()
        .then(|| path.to_string())
}

/// Which file of a path's pair a store entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairFile {
    Record,
    Journal,
}

/// The workspace path whose record the entry `rel` set aside under `dir` is,
/// or whose journal, when its name spells a set-aside record's or journal's.
fn aside_path(dir: &str, rel: &str) -> Option<String> {
    aside_entry(dir, rel).map(|(path, _)| path)
}

/// The workspace path the entry `rel` set aside under `dir` is for, and which
/// file of its pair it is: `<path>.json` or `<path>.journal`, with `~N`
/// after it when an earlier one held that name, or the same name in a
/// numbered set-aside directory ([`as_first_aside`]).
fn aside_entry(dir: &str, rel: &str) -> Option<(String, PairFile)> {
    let rel = as_first_aside(rel);
    let name = rel.strip_prefix(dir)?.strip_prefix('/')?;
    [(".json", PairFile::Record), (".journal", PairFile::Journal)]
        .into_iter()
        .find_map(|(suffix, file)| {
            let path = match name.rsplit_once(&format!("{suffix}~")) {
                Some((path, n)) if !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()) => {
                    path
                }
                _ => name.strip_suffix(suffix)?,
            };
            chan_workspace::fs_ops::validate_rel(path)
                .is_ok()
                .then(|| (path.to_string(), file))
        })
}

/// The store entry or part `rel` as named under its kind's own set-aside
/// directory where it is in a numbered one, `unusable/<kind>~N/`
/// ([`in_set_aside`](chan_workspace::sidecar_store::in_set_aside)): a copy
/// whose numbered name is too long for the file system is set aside there,
/// and is of the same document as the same path under `unusable/<kind>/`.
/// Any other entry is named as it is.
fn as_first_aside(rel: &str) -> Cow<'_, str> {
    match chan_workspace::sidecar_store::in_set_aside(rel) {
        Some((kind, under, n)) if n > 1 => {
            Cow::Owned(format!("{RECOVERY_SET_ASIDE}/{kind}/{under}"))
        }
        _ => Cow::Borrowed(rel),
    }
}

/// Whether `part` is the store directory `dir` or under it: `dir` itself,
/// with or without its trailing slash, or a path that goes on from it at a
/// `/`, so `v1/documents_extra` is not under `v1/documents`.
fn under(dir: &str, part: &str) -> bool {
    part.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The workspace path the records under a part of the store under `dir`
/// are for: `./`, the whole workspace, for `dir` itself; the directory, with
/// its trailing slash, for a directory; the document's or drawing's path for
/// an entry that spells a file of one (a set-aside one's, numbered or not,
/// in a numbered directory of the kind or not, when `aside`; in the live
/// documents directory, a journal's as well as a record's), and the entry as
/// a directory for anything else.
fn covered_path(dir: &str, part: &str, aside: bool) -> String {
    let named = if aside {
        as_first_aside(part)
    } else {
        Cow::Borrowed(part)
    };
    let part = named.as_ref();
    let spelled = if aside {
        aside_path(dir, part)
    } else {
        recorded_path(dir, part).or_else(|| {
            (dir == records_dir(RecoveryKind::Document))
                .then(|| journaled_path(dir, part))
                .flatten()
        })
    };
    match part
        .strip_prefix(dir)
        .map(|rest| rest.trim_start_matches('/'))
    {
        None | Some("") => "./".to_string(),
        Some(rest) if rest.ends_with('/') => rest.to_string(),
        Some(rest) => spelled.unwrap_or_else(|| format!("{rest}/")),
    }
}

/// Probing either registry must not create a store or sync its ancestors.
pub(super) fn existing_store(workspace: &Workspace) -> Result<Option<SidecarStore>, ChanError> {
    SidecarStore::open_existing(workspace.paths().editor_sessions.clone())
}

/// The workspace path of every record of `kind` in the store, whatever the
/// record holds, and of every document's journal, with a record or not. A
/// store entry whose name spells neither is left out, and so is what the
/// store could not read.
pub(crate) fn list(workspace: &Workspace, kind: RecoveryKind) -> Result<Vec<String>, ChanError> {
    list_records(workspace, kind, false)
}

/// A repair can reopen the tenant only after a complete inventory.
pub(crate) fn list_for_repair(
    workspace: &Workspace,
    kind: RecoveryKind,
) -> Result<Vec<String>, ChanError> {
    list_records(workspace, kind, true)
}

fn list_records(
    workspace: &Workspace,
    kind: RecoveryKind,
    strict: bool,
) -> Result<Vec<String>, ChanError> {
    let dir = records_dir(kind);
    let Some(store) = existing_store(workspace)? else {
        return Ok(Vec::new());
    };
    let listing = store.list(&dir)?;
    if strict {
        if let Some(file) = listing.unreadable.first() {
            return Err(ChanError::Io(format!(
                "cannot list editor recovery at {file}"
            )));
        }
    }
    Ok(listed_paths(kind, &dir, &listing.records))
}

/// Remove from `store` the records that hold no text a file lacks, documents
/// and drawings, as every open sweeps them: a clean or removed record, and
/// an older release's skipped marker, which that release left behind. What
/// cannot be read or used, and every dirty or conflicted record, stays. A
/// document's void journal left alone is removed, and so is a void journal
/// beside a record this sweeps, once the record's removal is `Done`. A
/// journal of the record's own id is kept by a verified copy before its
/// record is removed, and removed after it; where the copy is not `Done`
/// the whole pair stays. A damaged journal of another id stays for a load to
/// preserve.
///
/// The step a forget's guard runs under the workspace's writer lock before
/// it looks at the store
/// ([`SettleRecords`](chan_workspace::SettleRecords)), so records an older
/// release left settled do not refuse a forget of a workspace no open has
/// swept since.
pub fn settle_recovery_records(store: &SidecarStore) {
    for kind in [RecoveryKind::Document, RecoveryKind::Scene] {
        let dir = records_dir(kind);
        let listing = match store.list(&dir) {
            Ok(listing) => listing,
            Err(error) => {
                tracing::warn!(?kind, %error, "the recovery records cannot be listed to settle");
                continue;
            }
        };
        for path in listed_paths(kind, &dir, &listing.records) {
            if kind == RecoveryKind::Document {
                settle_pair(store, &path);
                continue;
            }
            let settled = match read_in(store, kind, &path) {
                Ok(Stored::Skipped) => true,
                Ok(Stored::Record(record)) => matches!(
                    record.lifecycle,
                    RecoveryState::Clean | RecoveryState::Removed
                ),
                _ => false,
            };
            if !settled {
                continue;
            }
            let removed = recovery_path(kind, &path).and_then(|rel| store.remove(&rel));
            if let Err(error) = removed {
                tracing::warn!(path, ?kind, %error, "a settled recovery record could not be removed");
            }
        }
    }
}

/// [`settle_recovery_records`] for a document's `path`: its record when it
/// holds no text a file lacks, and then its journal when that is void or
/// kept; a void journal alone. A journal of the record's own id
/// ([`kept_beside_settled`]) is kept first, by a verified copy as a load
/// keeps it, and a copy that is not `Done` leaves the whole pair where it
/// is. A damaged journal of another id stays for a load to preserve.
fn settle_pair(store: &SidecarStore, path: &str) {
    let (record, journal) = match read_pair_in(store, path) {
        Ok(Pair::Alone(Lone::Void)) => (false, true),
        Ok(Pair::Skipped(lone)) => (true, lone == Some(Lone::Void)),
        Ok(Pair::Record { record, journal }) if settled(&record) => {
            match kept_beside_settled(&journal) {
                Some(reason) => {
                    if let Err(error) = keep_journal(store, path, reason) {
                        tracing::warn!(
                            path,
                            %error,
                            "a journal beside a settled document recovery record could not be kept; the pair stays"
                        );
                        return;
                    }
                    (true, true)
                }
                None => (true, matches!(journal, Beside::Void)),
            }
        }
        _ => return,
    };
    let removed = |rel: Result<String, ChanError>| {
        let outcome = match rel {
            Ok(rel) => store.remove_reported(&rel),
            Err(error) => Outcome::NotDone(error),
        };
        match outcome.into_result() {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(path, %error, "a settled document recovery file could not be removed");
                false
            }
        }
    };
    if record && !removed(recovery_path(RecoveryKind::Document, path)) {
        return;
    }
    if journal {
        removed(journal_path(path));
    }
}

/// Whether `record` holds no text a file lacks: clean or removed.
fn settled(record: &RecoveryRecord) -> bool {
    matches!(
        record.lifecycle,
        RecoveryState::Clean | RecoveryState::Removed
    )
}

/// Why `journal`, beside a record that holds nothing unwritten, is kept by a
/// verified copy before anything sweeps the pair: it names the record's own
/// id, which no writer leaves beside such a record, so it may hold batches
/// nobody else has, whether it replays, holds content damage or has its
/// framing damaged after the frames it replays. `None` for no journal and
/// for one that is not the record's.
fn kept_beside_settled(journal: &Beside) -> Option<&str> {
    match journal {
        Beside::Replayed(head) if head.damaged_after => Some(JOURNAL_DAMAGED),
        Beside::Replayed(_) => Some(JOURNAL_BESIDE_SETTLED),
        Beside::ContentDamage(reason) => Some(reason),
        Beside::None | Beside::Void | Beside::Damaged => None,
    }
}

/// A record this reader cannot use, set aside in its store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnusableRecord {
    /// The workspace path it is a record of.
    pub path: String,
    /// Where it is: the store's directory joined with its place there.
    pub record: PathBuf,
    /// Why it cannot be used.
    pub reason: String,
}

impl UnusableRecord {
    /// The notice that tells the person of it.
    pub(crate) fn notice(&self) -> RecoveryNotice {
        RecoveryNotice::Unusable {
            path: self.path.clone(),
            record: self.record.to_string_lossy().into_owned(),
            reason: self.reason.clone(),
        }
    }
}

/// A record a read failed on for an I/O error: it stays where it is, and a
/// wipe's refusal names where that is, for the person to fix what keeps it
/// from being read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnreadableRecord {
    /// The workspace path it is a record of.
    pub path: String,
    /// Where it is: the store's directory joined with its place there.
    pub record: PathBuf,
}

/// What the record store holds that no file does, which a wipe of the store
/// would lose: the paths of that text, the records among them that this
/// reader cannot use, with where they are and why, and those it could not
/// read, with where they are; and, for a wipe of the drafts, the drafts that
/// hold text, by name.
#[derive(Debug, Default)]
pub(crate) struct Unsettled {
    pub paths: Vec<String>,
    pub unusable: Vec<UnusableRecord>,
    pub unreadable: Vec<UnreadableRecord>,
    pub drafts: Vec<String>,
}

impl Unsettled {
    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
            && self.unusable.is_empty()
            && self.unreadable.is_empty()
            && self.drafts.is_empty()
    }

    /// Add `other` to this, each path and each record named once.
    pub(crate) fn extend(&mut self, other: Unsettled) {
        self.paths.extend(other.paths);
        self.paths.sort();
        self.paths.dedup();
        self.unusable.extend(other.unusable);
        self.unusable
            .sort_by(|a, b| (&a.path, &a.record).cmp(&(&b.path, &b.record)));
        self.unusable.dedup();
        self.unreadable.extend(other.unreadable);
        self.unreadable
            .sort_by(|a, b| (&a.path, &a.record).cmp(&(&b.path, &b.record)));
        self.unreadable.dedup();
        self.drafts.extend(other.drafts);
        self.drafts.sort();
        self.drafts.dedup();
    }
}

/// What the store may hold of `kind` that no file does: the path of every
/// dirty or conflicted record, of every record that cannot be read or used
/// (which may be either), and of every part of the store that cannot be read
/// ([`covered_path`]). A record this reader cannot use, a drawing's whose
/// drawing does not parse included, is set aside here, if it is not yet, and
/// is named with its place and reason; one a read fails on for an I/O error
/// is named by its path and left where it is. An Everything reset, which
/// wipes the store, refuses while any is left.
pub(crate) fn unsettled(workspace: &Workspace, kind: RecoveryKind) -> Unsettled {
    match existing_store(workspace) {
        Ok(Some(store)) => unsettled_in(&store, kind, || workspace.editor_sessions()),
        Ok(None) => Unsettled::default(),
        Err(error) => {
            tracing::warn!(?kind, %error, "the recovery records cannot be opened");
            Unsettled {
                paths: vec!["./".to_string()],
                ..Unsettled::default()
            }
        }
    }
}

/// [`unsettled`] in `store`.
fn unsettled_in<'a>(
    store: &SidecarStore,
    kind: RecoveryKind,
    writer: impl Fn() -> Result<&'a SidecarStore, ChanError>,
) -> Unsettled {
    let dir = records_dir(kind);
    let mut found = Unsettled::default();
    match store.list(&dir) {
        Err(error) => {
            tracing::warn!(?kind, %error, "the recovery records cannot be listed");
            found.paths.push(covered_path(&dir, &dir, false));
        }
        Ok(listing) => {
            found.paths.extend(
                listing
                    .unreadable
                    .iter()
                    .map(|part| covered_path(&dir, part, false)),
            );
            for path in listed_paths(kind, &dir, &listing.records) {
                if kind == RecoveryKind::Document {
                    if pair_unsettled(store, &path, &mut found, &writer) {
                        found.paths.push(path);
                    }
                    continue;
                }
                // Why the record cannot be used, if it is one this reader
                // cannot use: a drawing's is judged by its drawing too, as the
                // open and an attach judge it.
                let unusable = match read_in(store, kind, &path) {
                    Ok(Stored::Missing | Stored::Skipped) => continue,
                    Ok(Stored::Record(record))
                        if matches!(
                            record.lifecycle,
                            RecoveryState::Clean | RecoveryState::Removed
                        ) =>
                    {
                        continue
                    }
                    Ok(Stored::Record(record)) if kind == RecoveryKind::Scene => {
                        crate::path_gate::scene_sessions::usable_scene_record(&path, record).err()
                    }
                    Ok(Stored::Record(_)) => None,
                    Ok(Stored::Unusable(error)) => Some(error.to_string()),
                    Ok(Stored::Unreadable(error)) | Err(error) => {
                        tracing::warn!(path, ?kind, %error, "a recovery record cannot be read");
                        found.unreadable.push(UnreadableRecord {
                            path: path.clone(),
                            record: store.root().join(format!("{dir}/{path}.json")),
                        });
                        None
                    }
                };
                if let Some(reason) = unusable {
                    if let Err(moved) =
                        writer().and_then(|store| set_aside_in(store, kind, &path, &reason))
                    {
                        found.unusable.push(UnusableRecord {
                            record: store.root().join(format!("{dir}/{path}.json")),
                            reason: format!("{reason}; it could not be set aside: {moved}"),
                            path: path.clone(),
                        });
                    }
                }
                found.paths.push(path);
            }
        }
    }
    let aside = unusable_in(store, kind);
    found.paths.extend(
        aside
            .unreadable
            .iter()
            .map(|part| covered_path(&aside_dir(kind), part, true)),
    );
    found.extend(Unsettled {
        paths: aside
            .records
            .iter()
            .map(|record| record.path.clone())
            .collect(),
        unusable: aside.records,
        ..Unsettled::default()
    });
    found
}

/// Whether a document's pair at `path` holds text a file lacks or an
/// artifact, adding to `found` what it is and where: a dirty or conflicted
/// record, a record this reader cannot use (set aside here, or named where it
/// is when that fails), a journal alone that is not void, beside a record
/// that holds no text a journal whose framing is damaged or one of the
/// record's own id ([`kept_beside_settled`]), which stays named until a copy
/// of it is made and the pair swept, and either file when it cannot be read
/// or is not a regular file.
fn pair_unsettled<'a>(
    store: &SidecarStore,
    path: &str,
    found: &mut Unsettled,
    writer: impl FnOnce() -> Result<&'a SidecarStore, ChanError>,
) -> bool {
    let dir = records_dir(RecoveryKind::Document);
    let place = |file: &str| store.root().join(format!("{dir}/{path}.{file}"));
    let held_journal = |found: &mut Unsettled, reason: &str| {
        found.unusable.push(UnusableRecord {
            path: path.to_string(),
            record: place("journal"),
            reason: reason.to_string(),
        });
    };
    match read_pair_in(store, path) {
        Ok(Pair::Nothing | Pair::Alone(Lone::Void) | Pair::Skipped(None | Some(Lone::Void))) => {
            false
        }
        Ok(Pair::Alone(Lone::Damaged) | Pair::Skipped(Some(Lone::Damaged))) => {
            held_journal(found, JOURNAL_DAMAGED);
            true
        }
        Ok(Pair::Record { record, journal }) if settled(&record) => {
            let held = match &journal {
                Beside::Damaged => Some(JOURNAL_DAMAGED),
                journal => kept_beside_settled(journal),
            };
            if let Some(reason) = held {
                held_journal(found, reason);
            }
            held.is_some()
        }
        Ok(Pair::Record { .. }) => true,
        Ok(Pair::Unusable(error)) => {
            let reason = error.to_string();
            if let Err(error) = writer()
                .and_then(|store| set_aside_in(store, RecoveryKind::Document, path, &reason))
            {
                found.unusable.push(UnusableRecord {
                    path: path.to_string(),
                    record: place("json"),
                    reason: format!("{reason}; it could not be set aside: {error}"),
                });
            }
            true
        }
        Ok(Pair::Refused { file, kind }) => {
            found.unusable.push(UnusableRecord {
                path: path.to_string(),
                record: store.root().join(file),
                reason: format!("it is a {kind}, not a regular file, and cannot be set aside"),
            });
            true
        }
        Ok(Pair::Unreadable { file, error }) => {
            tracing::warn!(path, %error, "a document recovery file cannot be read");
            found.unreadable.push(UnreadableRecord {
                path: path.to_string(),
                record: store.root().join(file),
            });
            true
        }
        Err(error) => {
            tracing::warn!(path, %error, "a document recovery record cannot be read");
            found.unreadable.push(UnreadableRecord {
                path: path.to_string(),
                record: place("json"),
            });
            true
        }
    }
}

/// Why a drawing record that reads as a record is unusable: a drawing it
/// holds does not parse. The same words whether the record is met in its
/// place or read again where it was set aside.
pub(crate) const UNREADABLE_DRAWING: &str = "the drawing it holds cannot be read";

/// The records of `kind` set aside in a store, in [`aside_dir`] and in the
/// numbered directories of the kind beside it, and the parts of where they
/// are set aside that cannot be read.
pub(crate) struct Aside {
    pub records: Vec<UnusableRecord>,
    pub unreadable: Vec<String>,
}

/// The records of `kind` set aside in `workspace`'s store, each with why it
/// cannot be used, read again from what it holds.
pub(crate) fn unusable(workspace: &Workspace, kind: RecoveryKind) -> Vec<UnusableRecord> {
    match existing_store(workspace) {
        Ok(Some(store)) => unusable_in(&store, kind).records,
        Ok(None) | Err(_) => Vec::new(),
    }
}

fn unusable_in(store: &SidecarStore, kind: RecoveryKind) -> Aside {
    let dir = aside_dir(kind);
    // The whole set-aside tree, which the listing descends into whole: the
    // kind's own directory and the numbered ones beside it are kept by kind,
    // the entries by `aside_entry` and the parts that cannot be read here.
    let listing = match store.list(RECOVERY_SET_ASIDE) {
        Ok(listing) => listing,
        Err(error) => {
            tracing::warn!(?kind, %error, "the set-aside recovery records cannot be listed");
            return Aside {
                records: Vec::new(),
                unreadable: vec![dir],
            };
        }
    };
    let mut records: Vec<UnusableRecord> = listing
        .records
        .iter()
        .filter_map(|rel| {
            let (path, file) = aside_entry(&dir, rel)?;
            if file == PairFile::Journal {
                return Some(UnusableRecord {
                    record: store.root().join(rel),
                    reason: journal_reason(store, rel),
                    path,
                });
            }
            let reason = match load_inner(store, kind, &path, rel) {
                Err(error) | Ok(Stored::Unusable(error) | Stored::Unreadable(error)) => {
                    error.to_string()
                }
                Ok(Stored::Record(_)) if kind == RecoveryKind::Scene => {
                    UNREADABLE_DRAWING.to_string()
                }
                Ok(_) => "set aside as unusable".to_string(),
            };
            Some(UnusableRecord {
                record: store.root().join(rel),
                path,
                reason,
            })
        })
        .collect();
    records.sort_by(|a, b| (&a.path, &a.record).cmp(&(&b.path, &b.record)));
    let unreadable = listing
        .unreadable
        .into_iter()
        .filter(|part| {
            chan_workspace::sidecar_store::in_set_aside(part)
                .is_none_or(|(named, _, _)| named == kind.directory())
        })
        .collect();
    Aside {
        records,
        unreadable,
    }
}

/// Why a journal's file, the store entry `rel`, is set aside, read again
/// from its framing alone: a journal set aside beside its record may be
/// whole, and whose it was is not told by the file.
fn journal_reason(store: &SidecarStore, rel: &str) -> String {
    match store.read_strict(rel, FILE_LIMIT as u64) {
        Err(error) => error.to_string(),
        Ok(StrictRead::OverBound { .. }) => JOURNAL_OVER_BOUND.to_string(),
        Ok(StrictRead::NotRegular(kind)) => format!("it is a {kind}, not a regular file"),
        Ok(StrictRead::Bytes(bytes)) if journal_frames::walk(&bytes).end == End::Damaged => {
            JOURNAL_DAMAGED.to_string()
        }
        Ok(StrictRead::Absent | StrictRead::Bytes(_)) => JOURNAL_SET_ASIDE.to_string(),
    }
}

/// Why a document's journal is set aside: its framing is damaged, so it is
/// never replayed.
const JOURNAL_DAMAGED: &str = "the journal's framing is damaged";

/// Why a document's journal is preserved: it names the id of a record that
/// holds nothing unwritten (clean or removed), which no writer extends.
const JOURNAL_BESIDE_SETTLED: &str = "the journal extends a record that holds no unsaved text";

/// Why a document's journal over its bound is set aside: no writer makes one.
const JOURNAL_OVER_BOUND: &str = "the journal is over its size bound";

/// Why a journal whose framing is whole is set aside: its record could not
/// be used, or its batches did not replay over its record.
const JOURNAL_SET_ASIDE: &str = "a journal set aside with its record or for its content";

/// Set `path`'s record of `kind`, which this reader cannot use for
/// `reason`, aside in `workspace`'s store, so no session removes or writes
/// over it, and return each file set aside where it is now: a document's
/// with its journal, by verified copies ([`set_aside_pair_in`]), a
/// drawing's moved ([`move_aside_in`]). A record already gone sets nothing
/// aside.
pub(crate) fn set_aside(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
    reason: &str,
) -> Result<Vec<UnusableRecord>, ChanError> {
    set_aside_in(workspace.editor_sessions()?, kind, path, reason)
}

fn set_aside_in(
    store: &SidecarStore,
    kind: RecoveryKind,
    path: &str,
    reason: &str,
) -> Result<Vec<UnusableRecord>, ChanError> {
    match kind {
        RecoveryKind::Document => set_aside_pair_in(store, path, reason),
        RecoveryKind::Scene => Ok(move_aside_in(store, kind, path, reason)?
            .into_iter()
            .collect()),
    }
}

/// Set a document's record that this reader cannot use for `reason` aside
/// with its journal, each preserved by a verified copy
/// ([`SidecarStore::copy_aside`]) at the first free name under
/// [`aside_dir`] (the two need not share a number): the journal first, if
/// one is at its name, then the record. Only once both copies are `Done` is
/// the record removed, and only once that is `Done` the journal, so a kill
/// at any point leaves the record at its name until both copies are
/// complete, and the next load judges it again and copies again: a file
/// found under `unusable/` is never proof. A copy that is not `Done` removes
/// nothing and is the error, whatever its error's kind; only a source the
/// copy found absent at its name ([`CopyAside::SourceAbsent`]) needs no copy.
fn set_aside_pair_in(
    store: &SidecarStore,
    path: &str,
    reason: &str,
) -> Result<Vec<UnusableRecord>, ChanError> {
    let kind = RecoveryKind::Document;
    let record = recovery_path(kind, path)?;
    let journal_reason = format!("set aside with its record, which cannot be used: {reason}");
    let mut aside = Vec::new();
    for (from, to, why) in [
        (
            journal_path(path)?,
            format!("{}/{path}.journal", aside_dir(kind)),
            journal_reason.as_str(),
        ),
        (
            record.clone(),
            format!("{}/{path}.json", aside_dir(kind)),
            reason,
        ),
    ] {
        match store.copy_aside(&from, &to) {
            CopyAside::Done(copy) => aside.push(UnusableRecord {
                path: path.to_string(),
                record: store.root().join(copy),
                reason: why.to_string(),
            }),
            CopyAside::SourceAbsent => {}
            CopyAside::NotDone(error) | CopyAside::Unknown(error) => return Err(error),
        }
    }
    // Once the unusable record is gone an older clean image would
    // become selectable. Retire it while the record still fences the key.
    let key = lineage::Key::new(path)?;
    let metadata = key.read(store)?;
    store.remove_reported(&key.tail).into_result()?;
    match metadata {
        lineage::Metadata::Damaged => key.quarantine(store)?,
        lineage::Metadata::Missing | lineage::Metadata::Images(_) => {
            key.publish(store, None, None).into_result()?;
        }
    }
    store.remove_reported(&record).into_result()?;
    remove_journal(store, path);
    tracing::warn!(
        path,
        reason,
        aside = ?aside.iter().map(|copy| copy.record.display().to_string()).collect::<Vec<_>>(),
        "set aside a document recovery record this reader cannot use, with its journal"
    );
    Ok(aside)
}

/// Move a drawing's record at `path`, which this reader cannot use for
/// `reason`, aside, to the first free name past those earlier records of the
/// path hold, so a name is always found. A record already gone is `None`,
/// and only a look at the record's own name, before the move, that finds
/// nothing there says so. Every failure of the move is the error, a not
/// found included: the move answers one from its destination's side too,
/// with the record still at its name.
fn move_aside_in(
    store: &SidecarStore,
    kind: RecoveryKind,
    path: &str,
    reason: &str,
) -> Result<Option<UnusableRecord>, ChanError> {
    let from = recovery_path(kind, path)?;
    if matches!(store.classify(&from)?, WorkspacePath::Missing) {
        return Ok(None);
    }
    let first = format!("{}/{path}.json", aside_dir(kind));
    let mut n: u64 = 1;
    loop {
        let to = if n == 1 {
            first.clone()
        } else {
            format!("{first}~{n}")
        };
        match move_record(store, &from, &to) {
            Ok(()) => {
                tracing::warn!(
                    path,
                    ?kind,
                    reason,
                    aside = %store.root().join(&to).display(),
                    "set aside a recovery record this reader cannot use"
                );
                return Ok(Some(UnusableRecord {
                    path: path.to_string(),
                    record: store.root().join(&to),
                    reason: reason.to_string(),
                }));
            }
            Err(ChanError::PathAlreadyExists(_)) => {
                n = n
                    .checked_add(1)
                    .ok_or_else(|| ChanError::PathAlreadyExists(first.clone()))?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Move the record `from` to `to` in `store` ([`SidecarStore::move_record`]).
/// In a test, a fault armed for the store answers in the move's place
/// (`move_faults`).
fn move_record(store: &SidecarStore, from: &str, to: &str) -> Result<(), ChanError> {
    #[cfg(test)]
    if let Some(fault) = move_faults::take(store.root()) {
        return fault();
    }
    store.move_record(from, to)
}

/// A test's fault in the move of a drawing's record, which no seam of the
/// store reaches: armed for a store's root, the next move of a record in
/// that store answers what the fault answers, and moves nothing. Keyed by
/// the root, so tests running at once do not meet each other's faults.
#[cfg(test)]
mod move_faults {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    use chan_workspace::ChanError;

    type Fault = Box<dyn FnOnce() -> Result<(), ChanError> + Send>;

    static FAULTS: LazyLock<Mutex<HashMap<PathBuf, Fault>>> = LazyLock::new(Default::default);

    /// Removes its fault if no move met it.
    pub(super) struct Armed(PathBuf);

    impl Drop for Armed {
        fn drop(&mut self) {
            FAULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Arm `fault` for the next move of a record in the store at `root`.
    pub(super) fn arm(
        root: &Path,
        fault: impl FnOnce() -> Result<(), ChanError> + Send + 'static,
    ) -> Armed {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(root.to_path_buf(), Box::new(fault));
        Armed(root.to_path_buf())
    }

    /// The fault armed for the store at `root`, taken.
    pub(super) fn take(root: &Path) -> Option<Fault> {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(root)
    }
}

/// Classify the file of a record's `path` as the loaders judge it: a path
/// that runs through a file where a directory was can name no file, so it
/// is missing, as surely as a path whose file is gone. Any other error is
/// the error: a file that cannot be looked at is not missing.
pub(crate) fn classify_recorded_file(
    workspace: &Workspace,
    path: &str,
) -> Result<WorkspacePath, ChanError> {
    match workspace.classify_workspace_path(path) {
        Err(_) if parent_is_a_file(workspace, path) => Ok(WorkspacePath::Missing),
        classified => classified,
    }
}

/// Whether a directory `path` runs through is a file now (or another entry
/// that is not a directory, a symlink aside).
fn parent_is_a_file(workspace: &Workspace, path: &str) -> bool {
    let mut parent = String::new();
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        if names.peek().is_none() {
            break;
        }
        if !parent.is_empty() {
            parent.push('/');
        }
        parent.push_str(name);
        match workspace.classify_workspace_path(&parent) {
            Ok(WorkspacePath::Directory(_)) => {}
            Ok(WorkspacePath::Regular(_)) => return true,
            Ok(WorkspacePath::Special(kind)) => {
                return !matches!(kind, chan_workspace::PathKind::Symlink)
            }
            Ok(WorkspacePath::Missing) | Err(_) => return false,
        }
    }
    false
}

/// Remove `path`'s record of `kind`; a record already gone is removed. A
/// document's journal is removed after it, once the record's removal is
/// `Done`: a journal alone is void.
pub(crate) fn remove(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<(), ChanError> {
    let store = workspace.editor_sessions()?;
    store.remove(&recovery_path(kind, path)?)?;
    match kind {
        RecoveryKind::Document => store.remove(&journal_path(path)?),
        RecoveryKind::Scene => Ok(()),
    }
}

/// Remove `path`'s document pair, which holds no text a session needs: the
/// record, then its journal once the record's removal is `Done`, answering
/// what the record's removal answered. A record whose removal is not `Done`
/// keeps its journal; a journal whose removal is not `Done` is logged and
/// left, alone and so void, for a later load.
pub(crate) fn remove_pair(workspace: &Workspace, path: &str) -> Outcome<()> {
    let removed = remove_document_record(workspace, path);
    if let (Outcome::Done(()), Ok(store)) = (&removed, workspace.editor_sessions()) {
        remove_journal(store, path);
    }
    removed
}

/// Remove `path`'s document record alone, answering what the store's
/// removal answered. Its journal is its caller's to remove, and only once
/// this is `Done`.
pub(crate) fn remove_document_record(workspace: &Workspace, path: &str) -> Outcome<()> {
    let removed = workspace
        .editor_sessions()
        .and_then(|store| Ok((store, recovery_path(RecoveryKind::Document, path)?)));
    match removed {
        Ok((store, rel)) => store.remove_reported(&rel),
        Err(error) => Outcome::NotDone(error),
    }
}

/// Remove `path`'s journal, answering what the store's removal answered: a
/// journal its record no longer names, or whose record is gone, so void.
pub(crate) fn remove_document_journal(workspace: &Workspace, path: &str) -> Outcome<()> {
    let removed = workspace
        .editor_sessions()
        .and_then(|store| Ok((store, journal_path(path)?)));
    match removed {
        Ok((store, rel)) => store.remove_reported(&rel),
        Err(error) => Outcome::NotDone(error),
    }
}

/// Create `path`'s journal holding `first_bytes`, through the store's
/// exclusive creation ([`SidecarStore::create_exclusive`]): a regular file at
/// the journal's name is removed first, and the file made is durable before
/// `Done`. Answers the handle that alone appends to it.
pub(crate) fn create_document_journal(
    workspace: &Workspace,
    path: &str,
    first_bytes: &[u8],
) -> Outcome<AppendHandle> {
    let reached = workspace
        .editor_sessions()
        .and_then(|store| Ok((store, journal_path(path)?)));
    match reached {
        Ok((store, rel)) => store.create_exclusive(&rel, first_bytes),
        Err(error) => Outcome::NotDone(error),
    }
}

/// Remove `path`'s journal, which the record just published beside it voids
/// by naming another id. A removal that is not `Done` is logged and leaves
/// it for a later load, which finds it void.
pub(crate) fn remove_void_journal(workspace: &Workspace, path: &str) {
    match workspace.editor_sessions() {
        Ok(store) => remove_journal(store, path),
        Err(error) => {
            tracing::warn!(path, %error, "a document's journal could not be removed; left");
        }
    }
}

/// The documents whose store may hold a push's step that was refused once
/// its I/O began, by the store's root and the document's path. The set is
/// the process's, not a registry's or a tenant's: a session can be closed,
/// reaped or lost with its tenant, and the same process can serve the
/// workspace again from a new registry, whose load must not serve the
/// refused step. Keyed by the store's root, so a copy of a store carries no
/// mark.
static VOID_MARKS: Mutex<BTreeMap<PathBuf, BTreeSet<String>>> = Mutex::new(BTreeMap::new());

/// The set of void marks, entered also after a holder panicked: it holds
/// only paths, and a mark lost to a poisoned lock would let a load serve a
/// refused step.
fn void_marks() -> MutexGuard<'static, BTreeMap<PathBuf, BTreeSet<String>>> {
    VOID_MARKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The root the void marks of `workspace`'s store are keyed by: its path,
/// known without opening the store.
fn marks_root(workspace: &Workspace) -> &Path {
    &workspace.paths().editor_sessions
}

/// The mark of a push's step that carries text no commit holds yet, armed
/// before the step's first I/O. It is disarmed ([`Self::disarm`]) where the
/// step is known `NotDone` and where it is committed. Dropped armed, in every
/// other case (a step whose outcome is not known, a `Done` the push did not
/// commit, a job its push abandoned or whose result nobody received, a task
/// cancelled or unwound), it marks its document's path in its store
/// ([`marked`]), with no I/O and no way to fail.
pub(crate) struct ArmedMark(Option<(PathBuf, String)>);

impl ArmedMark {
    /// Arm the mark of `path` in `workspace`'s store.
    pub(crate) fn arm(workspace: &Workspace, path: &str) -> Self {
        Self(Some((
            marks_root(workspace).to_path_buf(),
            path.to_string(),
        )))
    }

    /// The step is settled, and the store holds nothing of it that the
    /// session does not.
    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for ArmedMark {
    fn drop(&mut self) {
        if let Some((root, path)) = self.0.take() {
            void_marks().entry(root).or_default().insert(path);
        }
    }
}

/// Whether `path` is marked in `workspace`'s store: its pair may hold a
/// push's step that was refused once its I/O began, so no load builds a
/// session from that pair.
pub(crate) fn marked(workspace: &Workspace, path: &str) -> bool {
    void_marks()
        .get(marks_root(workspace))
        .is_some_and(|paths| paths.contains(path))
}

/// Clear `path`'s mark in `workspace`'s store: its pair holds nothing of a
/// refused step, or what it held is kept as a draft.
pub(crate) fn unmark(workspace: &Workspace, path: &str) {
    let root = marks_root(workspace);
    let mut marks = void_marks();
    if let Some(paths) = marks.get_mut(root) {
        paths.remove(path);
        if paths.is_empty() {
            marks.remove(root);
        }
    }
}

/// What a load of a path's record finds, once the store is set right for
/// it: the record a session is built from, if the path has one it can use,
/// and what was set aside.
#[derive(Debug, Default)]
pub(crate) struct Load {
    /// The record, or none: no record, an older release's skipped marker,
    /// or a record this reader cannot use, set aside.
    pub record: Option<RecoveryRecord>,
    /// A document's journal replayed over `record`'s text; none for a
    /// record alone and for a drawing.
    pub head: Option<Replayed>,
    /// Whether the record's name holds an older release's skipped marker,
    /// which the open sweeps.
    pub skipped: bool,
    /// An unusable document pair was preserved and its selector removed.
    pub discarded: bool,
    /// The files this load set aside, each where it is now, for the load to
    /// tell of.
    pub aside: Vec<UnusableRecord>,
}

/// The record an attach or an open builds `path`'s session from, if it has
/// one it can use. A record it cannot use is set aside first, so the session
/// it builds from the file never removes or writes over it, and is told of
/// in [`Load::aside`]. A document's pair is read and set right as
/// [`load_document_in`] does.
///
/// A record the read fails on for an I/O error, and a store that cannot be
/// opened, refuse the load: a session built then could write or remove the
/// path's record once the store answers again, a record this load never
/// read.
pub(crate) fn load(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<Load, ChanError> {
    // A path that is not a workspace path has no record: refused, as before.
    recovery_path(kind, path)?;
    let Some(store) = existing_store(workspace)? else {
        return Ok(Load::default());
    };
    if kind == RecoveryKind::Document {
        // Mutations use the workspace's writer so repeated attempts to
        // preserve a damaged pair share its verified copies.
        return load_document_in(&store, path, || workspace.editor_sessions());
    }
    let mut load = Load::default();
    match read_in(&store, kind, path) {
        Ok(Stored::Record(record)) => load.record = Some(record),
        Ok(Stored::Missing) => {}
        Ok(Stored::Skipped) => load.skipped = true,
        Ok(Stored::Unusable(error)) => {
            load.aside
                .extend(set_aside(workspace, kind, path, &error.to_string())?);
        }
        Ok(Stored::Unreadable(error)) | Err(error) => return Err(refused(kind, path, &error)),
    }
    Ok(load)
}

/// The refusal of a load of `path`'s record of `kind` that cannot go on
/// for `error`, which is logged.
fn refused(kind: RecoveryKind, path: &str, error: &dyn std::fmt::Display) -> ChanError {
    tracing::warn!(path, ?kind, %error, "the recovery record cannot be read; load refused");
    ChanError::Io(format!(
        "the recovery record of {path} cannot be read ({error}); retry once it can"
    ))
}

/// What a document's journal is with no record to extend: alone, or beside
/// an older release's skipped marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lone {
    /// Its framing is whole or ends torn: removed, nothing of it read.
    Void,
    /// Its framing is damaged, or it is over its bound: preserved, then
    /// removed, and never replayed.
    Damaged,
}

/// What the journal beside a document's usable record is.
#[derive(Debug)]
pub(crate) enum Beside {
    /// No journal at its name.
    None,
    /// Not the record's (another id, or the record names none), its framing
    /// whole or torn: removed once the record is judged usable.
    Void,
    /// Not the record's, or over its bound, its framing damaged: preserved,
    /// then removed, and never replayed.
    Damaged,
    /// The record's, and a frame it verifies breaks a rule of the replay:
    /// preserved, then removed, and the record used alone.
    ContentDamage(String),
    /// The record's, replayed over its text. Where its framing is damaged
    /// after the replayed frames it is preserved before the replay is used;
    /// it stays at its name.
    Replayed(Replayed),
}

/// What a document's pair is, read whole: its record and its journal.
#[derive(Debug)]
pub(crate) enum Pair {
    /// Neither file.
    Nothing,
    /// A journal and no record.
    Alone(Lone),
    /// A record that reads and validates, and what is beside it. Its
    /// lifecycle is not judged here: a clean or removed one is swept by its
    /// loader or a forget's settle step, after any damage beside it, and a
    /// journal of its own id, is preserved.
    Record {
        record: Box<RecoveryRecord>,
        journal: Beside,
    },
    /// An older release's skipped marker, and the journal beside it judged
    /// as one alone.
    Skipped(Option<Lone>),
    /// A record this reader cannot use, by what it holds.
    Unusable(ChanError),
    /// A name that holds something other than a regular file, of the kind
    /// named: left where it is, as nothing can copy it.
    Refused { file: String, kind: &'static str },
    /// A read that failed for an I/O error: no verdict on either file.
    Unreadable { file: String, error: ChanError },
}

/// A cold reader or eviction may rely only on proved absence. The
/// zero-byte bound avoids reading an entire record to learn it exists.
pub(super) fn pair_absent(store: &SidecarStore, path: &str) -> Result<bool, ChanError> {
    for name in [
        recovery_path(RecoveryKind::Document, path)?,
        journal_path(path)?,
    ] {
        if !matches!(store.read_strict(&name, 0)?, StrictRead::Absent) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Invalidation committed, but a marker or void journal may have outlived
/// it. Apply the normal preservation rules before retrying retirement.
pub(super) fn finish_retirement(
    workspace: &Workspace,
    path: &str,
    index: &lineage::index::Index,
) -> Result<Vec<UnusableRecord>, ChanError> {
    let store = workspace.editor_sessions()?;
    let loaded = load_document_in(store, path, || Ok(store))?;
    if loaded
        .record
        .as_ref()
        .is_some_and(|record| !settled(record))
    {
        return Err(ChanError::Io(
            "document history still has a live recovery record".into(),
        ));
    }
    if loaded.record.is_some() || loaded.skipped {
        remove_pair(workspace, path).into_result()?;
    }
    index.retire(store, path)?;
    Ok(loaded.aside)
}

/// A failed cold publication has no live session to perform repair.
/// Stabilize the selector before a new load may discard either owner.
/// Return true only when the pair, selector and cache are all absent.
pub(super) fn stabilize_load(workspace: &Workspace, path: &str) -> Result<bool, ChanError> {
    let store = workspace.editor_sessions()?;
    match read_pair_in(store, path)? {
        Pair::Record { record, .. } => store_reported(workspace, &record).into_result()?,
        pair @ (Pair::Nothing | Pair::Alone(_) | Pair::Skipped(_)) => {
            let key = lineage::Key::new(path)?;
            match key.read(store)? {
                lineage::Metadata::Missing => {
                    // The first publication may not have reached its rename.
                    // Credit the absence only after its directory sync.
                    let absent = matches!(pair, Pair::Nothing);
                    if absent {
                        store.remove_reported(&key.tail).into_result()?;
                    }
                    store.remove_reported(&key.record).into_result()?;
                    return Ok(absent);
                }
                lineage::Metadata::Images(images) => {
                    if images.iter().any(|image| image.owner.is_some()) {
                        // The absent name may be an uncertain invalidation.
                        store_reported(workspace, &super::empty_record(path)).into_result()?;
                    } else {
                        key.publish(store, None, images.first()).into_result()?;
                    }
                }
                // The normal load preserves malformed files before reuse.
                lineage::Metadata::Damaged => {}
            }
        }
        Pair::Unusable(_) => {}
        Pair::Unreadable { error, .. } => return Err(error),
        Pair::Refused { file, kind } => return Err(ChanError::Io(format!("{file} is a {kind}"))),
    }
    Ok(false)
}

/// Read `path`'s document pair in `store`: the record, bounded by
/// [`RECOVERY_RECORD_LIMIT`], then the journal, bounded by its
/// [`FILE_LIMIT`], each by the store's strict read, and judge the journal
/// beside what is known of the record ([`journal::judge`]). Nothing is
/// moved, removed or written. An error is the path's own: it is not a
/// workspace path.
pub(super) fn read_pair_in(store: &SidecarStore, path: &str) -> Result<Pair, ChanError> {
    let record_rel = recovery_path(RecoveryKind::Document, path)?;
    let journal_rel = journal_path(path)?;
    let record = match store.read_strict(&record_rel, RECOVERY_RECORD_LIMIT) {
        Ok(read) => read,
        Err(error) => {
            return Ok(Pair::Unreadable {
                file: record_rel,
                error,
            })
        }
    };
    let journal = match store.read_strict(&journal_rel, FILE_LIMIT as u64) {
        Ok(read) => read,
        Err(error) => {
            return Ok(Pair::Unreadable {
                file: journal_rel,
                error,
            })
        }
    };
    let record = match record {
        StrictRead::Absent => None,
        StrictRead::NotRegular(kind) => {
            return Ok(Pair::Refused {
                file: record_rel,
                kind,
            })
        }
        StrictRead::OverBound { .. } => Some(Parsed::Unusable(over_record_limit())),
        StrictRead::Bytes(bytes) => Some(parse_record(&bytes, RecoveryKind::Document, path)),
    };
    // A journal's bytes, `None` for one over its bound.
    let journal = match journal {
        StrictRead::Absent => None,
        StrictRead::NotRegular(kind) => {
            return Ok(Pair::Refused {
                file: journal_rel,
                kind,
            })
        }
        StrictRead::OverBound { .. } => Some(None),
        StrictRead::Bytes(bytes) => Some(Some(bytes)),
    };
    let lone = |journal: Option<Option<Vec<u8>>>| {
        journal.map(
            |bytes| match bytes.map(|bytes| journal::judge(&bytes, None)) {
                Some(Judgement::Void) => Lone::Void,
                _ => Lone::Damaged,
            },
        )
    };
    Ok(match record {
        None => lone(journal).map_or(Pair::Nothing, Pair::Alone),
        Some(Parsed::Skipped) => Pair::Skipped(lone(journal)),
        Some(Parsed::Unusable(error)) => Pair::Unusable(error),
        Some(Parsed::Record(record)) => {
            let journal = match journal {
                None => Beside::None,
                Some(None) => Beside::Damaged,
                Some(Some(bytes)) => judge_beside(&bytes, &record),
            };
            Pair::Record {
                record: Box::new(record),
                journal,
            }
        }
    })
}

/// Judge a journal's `bytes` beside the usable `record`.
fn judge_beside(bytes: &[u8], record: &RecoveryRecord) -> Beside {
    let content = &record.authority.content;
    let text = if content.contains('\r') {
        Cow::Owned(super::normalize_lf(content.clone()))
    } else {
        Cow::Borrowed(content.as_str())
    };
    let view = RecordView {
        journal: record.journal.as_deref(),
        version: record.authority.version,
        text: &text,
        len16: utf16_len(&text),
        write_budget: record.authority.write_budget,
        conflicted: matches!(record.lifecycle, RecoveryState::Conflicted { .. }),
        intent: record.intent.as_ref(),
    };
    match journal::judge(bytes, Some(&view)) {
        Judgement::Void => Beside::Void,
        Judgement::DamagedStray => Beside::Damaged,
        Judgement::ContentDamage(reason) => Beside::ContentDamage(reason),
        Judgement::Replayed(replayed) => Beside::Replayed(replayed),
    }
}

/// Load `path`'s document pair in `store`, setting the store right for
/// what it finds ([`read_pair_in`]): a void journal is removed, alone or
/// once the record beside it is judged usable; a journal whose framing is
/// damaged, alone or beside a record of another id, and the record's own
/// journal with content damage, are preserved and then removed, and the
/// record is used alone; the record's own journal is replayed, and
/// preserved first where its framing is damaged after the frames replayed;
/// a record this reader cannot use is set aside with its journal. A journal
/// that names the id of a record holding nothing unwritten (clean or
/// removed), which no writer leaves there, is preserved too, before its
/// loader sweeps the pair.
///
/// Refused, with nothing moved, removed or swept: a read that failed for an
/// I/O error, a name that holds something other than a regular file, and a
/// preservation whose copy is not `Done`.
fn load_document_in<'a>(
    store: &SidecarStore,
    path: &str,
    writer: impl Fn() -> Result<&'a SidecarStore, ChanError>,
) -> Result<Load, ChanError> {
    let kind = RecoveryKind::Document;
    let mut load = Load::default();
    match read_pair_in(store, path)? {
        Pair::Nothing => {}
        Pair::Alone(lone) => settle_lone(writer()?, path, lone, &mut load.aside)?,
        Pair::Skipped(lone) => {
            load.skipped = true;
            if let Some(lone) = lone {
                settle_lone(writer()?, path, lone, &mut load.aside)?;
            }
        }
        Pair::Unusable(error) => {
            let aside =
                set_aside_in(writer()?, kind, path, &error.to_string()).map_err(|error| {
                    refused(kind, path, &format!("it cannot be set aside: {error}"))
                })?;
            load.aside.extend(aside);
            load.discarded = true;
        }
        Pair::Refused { file, kind: found } => {
            return Err(refused(
                kind,
                path,
                &format!("{file} is a {found}, not a regular file"),
            ));
        }
        Pair::Unreadable { error, .. } => return Err(refused(kind, path, &error)),
        Pair::Record { record, journal } => {
            match journal {
                Beside::None => {}
                Beside::Void => remove_journal(writer()?, path),
                Beside::Damaged => {
                    load.aside
                        .extend(preserve_journal(writer()?, path, JOURNAL_DAMAGED)?);
                    remove_journal(writer()?, path);
                }
                Beside::ContentDamage(reason) => {
                    tracing::error!(
                        path,
                        reason,
                        "a document's journal does not replay over its record; the record is used alone"
                    );
                    load.aside
                        .extend(preserve_journal(writer()?, path, &reason)?);
                    remove_journal(writer()?, path);
                }
                Beside::Replayed(head) => {
                    if head.damaged_after {
                        load.aside
                            .extend(preserve_journal(writer()?, path, JOURNAL_DAMAGED)?);
                    } else if settled(&record) {
                        // No writer leaves a journal of its id beside a record
                        // that holds nothing unwritten: an artifact, kept
                        // before the loader sweeps the pair.
                        load.aside.extend(preserve_journal(
                            writer()?,
                            path,
                            JOURNAL_BESIDE_SETTLED,
                        )?);
                    }
                    load.head = Some(head);
                }
            }
            load.record = Some(*record);
        }
    }
    Ok(load)
}

/// Set right `path`'s journal that has no record to extend: a damaged one is
/// preserved first, and then it is removed.
fn settle_lone(
    store: &SidecarStore,
    path: &str,
    lone: Lone,
    aside: &mut Vec<UnusableRecord>,
) -> Result<(), ChanError> {
    if lone == Lone::Damaged {
        aside.extend(preserve_journal(store, path, JOURNAL_DAMAGED)?);
    }
    remove_journal(store, path);
    Ok(())
}

/// Preserve `path`'s journal for a load ([`keep_journal`]): a copy that is
/// not `Done` refuses the load, whatever its error's kind.
fn preserve_journal(
    store: &SidecarStore,
    path: &str,
    reason: &str,
) -> Result<Option<UnusableRecord>, ChanError> {
    keep_journal(store, path, reason).map_err(|error| {
        refused(
            RecoveryKind::Document,
            path,
            &format!("its journal cannot be preserved: {error}"),
        )
    })
}

/// A receipt delta can be judged only after the base image is known.
/// Preserve a failed replay just as for other content damage.
pub(super) fn discard_damaged_journal(
    workspace: &Workspace,
    path: &str,
    reason: &str,
) -> Result<Option<UnusableRecord>, ChanError> {
    let store = workspace.editor_sessions()?;
    let aside = preserve_journal(store, path, reason)?;
    remove_journal(store, path);
    Ok(aside)
}

/// Keep `path`'s journal, set aside for `reason`: a verified copy of it at
/// the first free `<path>.journal[~N]` under [`aside_dir`], which leaves the
/// journal at its name. A journal the copy found absent at its name
/// ([`CopyAside::SourceAbsent`]) needs none. Every other copy that is not
/// `Done` is the error, whatever its error's kind.
fn keep_journal(
    store: &SidecarStore,
    path: &str,
    reason: &str,
) -> Result<Option<UnusableRecord>, ChanError> {
    let to = format!("{}/{path}.journal", aside_dir(RecoveryKind::Document));
    match store.copy_aside(&journal_path(path)?, &to) {
        CopyAside::Done(copy) => {
            let copy = store.root().join(copy);
            tracing::warn!(path, reason, copy = %copy.display(), "preserved a document's journal");
            Ok(Some(UnusableRecord {
                path: path.to_string(),
                record: copy,
                reason: reason.to_string(),
            }))
        }
        CopyAside::SourceAbsent => Ok(None),
        CopyAside::NotDone(error) | CopyAside::Unknown(error) => Err(error),
    }
}

/// Remove `path`'s journal, void or preserved. A removal that is not `Done`
/// leaves it for a later load, which judges it again.
fn remove_journal(store: &SidecarStore, path: &str) {
    let removed = match journal_path(path) {
        Ok(rel) => store.remove_reported(&rel).into_result(),
        Err(error) => Err(error),
    };
    if let Err(error) = removed {
        tracing::warn!(path, %error, "a document's journal could not be removed; left");
    }
}

/// Read `path`'s record of `kind` as the open-time loader sorts it. An error
/// is the store's own (it cannot be opened, or the record's path does not
/// validate); a record that cannot be used is [`Stored::Unusable`], and one
/// the read failed on for an I/O error [`Stored::Unreadable`].
pub(crate) fn read(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
) -> Result<Stored, ChanError> {
    let rel = recovery_path(kind, path)?;
    let Some(store) = existing_store(workspace)? else {
        return Ok(Stored::Missing);
    };
    Ok(load_inner(&store, kind, path, &rel).unwrap_or_else(Stored::Unreadable))
}

fn read_in(store: &SidecarStore, kind: RecoveryKind, path: &str) -> Result<Stored, ChanError> {
    let recovery_path = recovery_path(kind, path)?;
    Ok(load_inner(store, kind, path, &recovery_path).unwrap_or_else(Stored::Unreadable))
}

/// The record at `recovery_path` as the loader sorts it. A verdict on what
/// it holds is [`Stored::Unusable`]; an error is an I/O error of the read,
/// which says nothing of the record.
fn load_inner(
    store: &SidecarStore,
    kind: RecoveryKind,
    path: &str,
    recovery_path: &str,
) -> Result<Stored, ChanError> {
    let over_limit = || Stored::Unusable(over_record_limit());
    match store.classify(recovery_path)? {
        WorkspacePath::Missing => return Ok(Stored::Missing),
        WorkspacePath::Regular(stat) if stat.size <= RECOVERY_RECORD_LIMIT => {}
        WorkspacePath::Regular(_) => return Ok(over_limit()),
        WorkspacePath::Directory(_) | WorkspacePath::Special(_) => {
            return Ok(Stored::Unusable(ChanError::Io(
                "editor-session recovery record is not a regular file".into(),
            )));
        }
    }

    let mut reader = store.read_bytes_bounded(recovery_path)?;
    let capacity = usize::try_from(reader.stat().size)
        .unwrap_or(usize::MAX)
        .min(RECOVERY_RECORD_LIMIT as usize);
    let mut bytes = Vec::with_capacity(capacity);
    for chunk in &mut reader {
        let chunk = chunk?;
        let within = bytes
            .len()
            .checked_add(chunk.len())
            .is_some_and(|next_len| next_len as u64 <= RECOVERY_RECORD_LIMIT);
        if !within {
            return Ok(over_limit());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(match parse_record(&bytes, kind, path) {
        Parsed::Record(record) => Stored::Record(record),
        Parsed::Skipped => Stored::Skipped,
        Parsed::Unusable(error) => Stored::Unusable(error),
    })
}

/// What a record's bytes hold, judged for `path`'s record of `kind`.
enum Parsed {
    Record(RecoveryRecord),
    /// An older release's marker for a record that did not fit.
    Skipped,
    /// Nothing this reader can use.
    Unusable(ChanError),
}

fn parse_record(bytes: &[u8], kind: RecoveryKind, path: &str) -> Parsed {
    let stored: StoredRecovery = match serde_json::from_slice(bytes) {
        Ok(stored) => stored,
        Err(error) => {
            return Parsed::Unusable(ChanError::Io(format!(
                "parse editor-session recovery: {error}"
            )))
        }
    };
    match stored {
        StoredRecovery::Record(record) => match record.validate_identity(kind, path) {
            Ok(()) => Parsed::Record(*record),
            Err(error) => Parsed::Unusable(error),
        },
        StoredRecovery::Skipped(marker) => match marker.validate_identity(kind, path) {
            Ok(()) => Parsed::Skipped,
            Err(error) => Parsed::Unusable(error),
        },
    }
}

/// Why a record over the reader's limit is unusable.
fn over_record_limit() -> ChanError {
    ChanError::Io(format!(
        "editor-session recovery record exceeds {RECOVERY_RECORD_LIMIT} bytes"
    ))
}

/// How many numbered names a recovered draft tries past its first.
const DRAFT_NAME_TRIES: u32 = 64;

/// The longest draft name derived from a path, in bytes: well under the
/// usual 255-byte file name limit, with room for a numbered suffix.
const DRAFT_NAME_MAX: usize = 200;

/// The first draft name for the recovered text of `path`: the path with its
/// separators turned into dashes, under a prefix that keeps it from starting
/// with a dot and says what it is. A drawing's name leaves out the
/// `.excalidraw` its primary file adds back.
fn draft_name(kind: RecoveryKind, path: &str) -> String {
    let stem = match kind {
        RecoveryKind::Document => path,
        RecoveryKind::Scene => path.strip_suffix(".excalidraw").unwrap_or(path),
    };
    let mut name = String::from("recovered-");
    for c in stem.chars() {
        let c = if c == '/' || c == '\\' { '-' } else { c };
        if name.len() + c.len_utf8() > DRAFT_NAME_MAX {
            break;
        }
        name.push(c);
    }
    name
}

/// The primary file of the draft `name` that holds a recovered record of
/// `kind`, named as the drafts module finds a draft's primary beside its
/// attachments: a note's `draft.md`, a drawing's `<name>.excalidraw`.
fn draft_primary(kind: RecoveryKind, name: &str) -> String {
    match kind {
        RecoveryKind::Document => "draft.md".to_string(),
        RecoveryKind::Scene => format!("{name}.excalidraw"),
    }
}

/// Keep `text`, the text of `record` whose file is gone (a document's
/// journal replayed over it, or the record's own text), as a draft named
/// after its path, tell of the draft through `told` as soon as it is proven,
/// and then, with the draft held against writes, remove the record and, for
/// a document, its journal. Returns the notice `told` was given.
///
/// The draft is kept by [`keep_draft_proven`], through
/// [`Workspace::keep_recovered_draft`]: a name another draft holds is tried
/// again with a number, also when that draft holds this very text, since a
/// draft found on disk is never proof; only a draft this workspace object
/// published there is synced again instead of a second copy. A draft not
/// proven (`Proven`: every sync returned success and a look after them found
/// the draft's directory, marker and primary to be the ones synced), every
/// name taken (`PathAlreadyExists`, naming the first), or any error, keeps
/// the pair and is the error, so the caller holds the text in a session.
///
/// A proven draft is told of before its pair's removal is tried, whatever
/// that removal then answers, so a removal that half lands (its unlink took,
/// its directory's sync failed) leaves no draft holding the text untold. A
/// later load that proves the same draft tells of it again, which replaces
/// the notice ([`crate::path_gate::collab_sessions::keep_notices`]).
///
/// The pair then goes only while the draft is held against writes: the
/// draft's lifecycle is begun ([`Workspace::begin_draft_lifecycle`]), which
/// waits for the reads and writes pinned through the draft file facade to
/// end and refuses new ones; the draft is proven again under it, verify-only
/// ([`Workspace::reprove_recovered_draft`]), on the same name, lifetime ID
/// and text, which makes nothing at that name or any other, so a draft gone
/// or changed since is the reproof's error and never a draft made again;
/// and only a draft proven again lets the pair go, record first, its removal
/// `Done` before the journal's. A lifecycle that cannot be begun
/// (`BusyDraft`: a pin held past the wait), a reproof that is not `Proven`,
/// and a removal that is not `Done` keep the pair and are the error. What
/// follows is the caller's. The marked path's load and the load
/// of a pair whose text is not admitted refuse, and the next load in this
/// process proves the same draft again and removes the pair. The load over a
/// gone file, a document's open or a drawing's, holds the text in a session
/// in conflict with the missing file instead, and no further load of the
/// path comes while that session lives: the text is then in the draft, told
/// of, and in that session, until the session is closed and a later load
/// proves the same draft again and removes the pair. The hold ends when this
/// returns, an unwind included, and never retires the draft. While it lasts, a page's save or
/// read of that one draft is refused, for as long as the removal takes: a
/// removal that never returns (a store on a dead mount) holds the draft for
/// the life of the process, since a held lifecycle has no timeout.
pub(crate) fn keep_as_draft(
    workspace: &std::sync::Arc<Workspace>,
    record: &RecoveryRecord,
    text: &str,
    told: impl FnOnce(RecoveryNotice),
) -> Result<RecoveryNotice, ChanError> {
    keep_as_draft_with_index(
        workspace,
        record,
        text,
        told,
        &lineage::index::Index::default(),
    )
}

/// What [`keep_draft_proven`] made of a text, and [`publish_original_proven`]
/// of a staged original.
#[derive(Debug)]
pub(super) enum KeptDraft {
    /// The draft `name`, whose primary file is `primary`, holds the text, or
    /// the original, under the lifetime ID `id`, proven as
    /// [`Workspace::keep_recovered_draft`] proves a text.
    Proven {
        name: String,
        primary: String,
        id: String,
    },
    /// The draft `name` was published or synced again under `id` for the
    /// text, or the original, but it is not known to be durable there: a
    /// sync failed or a name changed meanwhile, which `error` says. No later
    /// name is tried.
    Unproven {
        name: String,
        id: String,
        error: ChanError,
    },
    /// Every name tried, `base` and its numbered names, is held by another
    /// draft, and none was made.
    Exhausted { base: String },
    /// Any other error, which ends the selection with nothing proven.
    Failed(ChanError),
}

/// Keep `text`, a text of `path` held in a session of `kind`, as a draft
/// and prove it durable there ([`Workspace::keep_recovered_draft`]): under
/// the path's draft name ([`draft_name`]), or where another draft holds
/// that, the first of its numbered names, `-2` up to `-65`
/// ([`DRAFT_NAME_TRIES`] past the first), that no other draft holds, each
/// with its kind's primary file ([`draft_primary`]). A name the keep finds
/// taken (`PathAlreadyExists`, also a draft holding this very text that
/// this workspace object did not keep) moves to the next; a draft this
/// workspace object kept there for the same text is synced and proven
/// again instead of a second copy. The first keep that does not find its
/// name taken ends the selection, whatever it answers. Nothing is announced
/// and no draft's lifecycle is taken: those are the caller's.
pub(super) fn keep_draft_proven(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
    text: &str,
) -> KeptDraft {
    let base = draft_name(kind, path);
    for name in draft_names(&base) {
        let primary = draft_primary(kind, &name);
        match workspace.keep_recovered_draft(&name, &primary, text) {
            Ok(RecoveredDraft::Proven { id }) => return KeptDraft::Proven { name, primary, id },
            Ok(RecoveredDraft::Unproven { id, error }) => {
                return KeptDraft::Unproven { name, id, error }
            }
            Err(ChanError::PathAlreadyExists(_)) => {}
            Err(error) => return KeptDraft::Failed(error),
        }
    }
    KeptDraft::Exhausted { base }
}

/// Publish `stage`, a file of `path` held in a session of `kind` that a
/// resolution staged whole ([`Workspace::stage_recovered_original`]), as a
/// draft and prove it durable there
/// ([`Workspace::publish_recovered_original`]), under the names
/// [`keep_draft_proven`] tries: the path's draft name ([`draft_name`]), or
/// where another draft holds that, the first of its numbered names, `-2` up
/// to `-65` ([`DRAFT_NAME_TRIES`] past the first), that no other draft
/// holds. A name the publication finds taken (`PathAlreadyExists`, `stage`
/// kept whole) moves to the next; a draft this workspace object published
/// there for an equal original (the same note, length and SHA-256) is
/// proven again instead of a second copy. The first publication that does
/// not find its name taken ends the selection, whatever it answers: a
/// filesystem with no native no-replace rename
/// ([`ChanError::NoReplaceUnsupported`]) has removed `stage` and is the
/// error. Nothing is announced and no draft's lifecycle is taken: those are
/// the caller's, and so is letting `stage` go, where its removal may block.
pub(super) fn publish_original_proven(
    workspace: &Workspace,
    kind: RecoveryKind,
    path: &str,
    stage: &mut chan_workspace::StagedOriginal,
) -> KeptDraft {
    let base = draft_name(kind, path);
    for name in draft_names(&base) {
        match workspace.publish_recovered_original(stage, &name) {
            Ok(RecoveredDraft::Proven { id }) => {
                let primary = draft_primary(kind, &name);
                return KeptDraft::Proven { name, primary, id };
            }
            Ok(RecoveredDraft::Unproven { id, error }) => {
                return KeptDraft::Unproven { name, id, error }
            }
            Err(ChanError::PathAlreadyExists(_)) => {}
            Err(error) => return KeptDraft::Failed(error),
        }
    }
    KeptDraft::Exhausted { base }
}

/// The names a recovered draft whose first name is `base` tries, in order:
/// `base`, then its numbered names, `-2` up to `-65` ([`DRAFT_NAME_TRIES`]
/// past the first).
fn draft_names(base: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(base.to_string())
        .chain((2..=DRAFT_NAME_TRIES + 1).map(move |n| format!("{base}-{n}")))
}

/// A document's live index must retire its history under the draft hold,
/// before the path can admit a replacement.
pub(super) fn keep_as_draft_with_index(
    workspace: &std::sync::Arc<Workspace>,
    record: &RecoveryRecord,
    text: &str,
    told: impl FnOnce(RecoveryNotice),
    index: &lineage::index::Index,
) -> Result<RecoveryNotice, ChanError> {
    let path = record.path.as_str();
    let (draft, primary, draft_id) = match keep_draft_proven(workspace, record.kind, path, text) {
        KeptDraft::Proven { name, primary, id } => (name, primary, id),
        KeptDraft::Unproven { name, id, error } => {
            tracing::warn!(
                path,
                draft = name,
                draft_id = id,
                %error,
                "a recovered text's draft is not known to be durable; its record stays"
            );
            return Err(error);
        }
        KeptDraft::Exhausted { base } => return Err(ChanError::PathAlreadyExists(base)),
        KeptDraft::Failed(error) => return Err(error),
    };
    tracing::info!(
        path,
        draft,
        "kept a recovered text whose file is gone as a draft"
    );
    let notice = RecoveryNotice::Draft {
        path: path.to_string(),
        draft: draft.clone(),
        draft_id: draft_id.clone(),
        cause: DraftCause::Recovery,
    };
    told(notice.clone());
    let _held = workspace.begin_draft_lifecycle(&draft, &draft_id)?;
    let payload = RecoveredPayload::Text {
        primary_leaf: &primary,
        content: text,
    };
    match workspace.reprove_recovered_draft(&draft, &draft_id, payload) {
        Ok(RecoveredDraft::Proven { .. }) => {}
        Ok(RecoveredDraft::Unproven { error, .. }) | Err(error) => return Err(error),
    }
    match record.kind {
        RecoveryKind::Document => {
            lineage::History::retire_pair(workspace, index, path, || remove_pair(workspace, path))
                .into_result()?;
        }
        RecoveryKind::Scene => {
            workspace
                .editor_sessions()?
                .remove_reported(&recovery_path(record.kind, path)?)
                .into_result()?;
        }
    }
    Ok(notice)
}

/// Write `record` in one pass under [`record_budget`] of its write budget.
/// A document's record is written by [`store_reported`], with `Done` as
/// success. A drawing's record that does not fit is refused with
/// `WriteTooLarge`, and the record it would have replaced is removed: what
/// the store keeps for the path is then nothing, never an older state of it.
pub(crate) fn store(workspace: &Workspace, record: &RecoveryRecord) -> Result<(), ChanError> {
    if record.kind == RecoveryKind::Document {
        return store_reported(workspace, record).into_result();
    }
    record.validate_identity(record.kind, &record.path)?;
    let recovery_path = recovery_path(record.kind, &record.path)?;
    let budget = record_budget(record.authority.write_budget);
    let mut overflow = false;
    let written = workspace.editor_sessions()?.write_atomic_stream(
        &recovery_path,
        AtomicWriteKind::Bytes,
        |sink| write_record(sink, record, budget, &mut overflow),
    );
    if overflow {
        tracing::warn!(
            path = record.path,
            ?record.kind,
            budget,
            "editor-session recovery record exceeds its budget; removing the older record"
        );
        remove(workspace, record.kind, &record.path)?;
        return Err(ChanError::WriteTooLarge {
            kind: "editor-session recovery record",
            size: budget.saturating_add(1),
            limit: budget,
        });
    }
    written.map(|_| ())
}

/// Publish a document's `record` in one pass under [`record_budget`] of its
/// write budget, through the store's record publication, and answer what
/// is known of it. A record that does not fit is `NotDone` with
/// `WriteTooLarge`, and nothing in the store is removed: the record it would
/// have replaced is the base a journal beside it extends.
pub(crate) fn store_reported(workspace: &Workspace, record: &RecoveryRecord) -> Outcome<()> {
    match workspace.editor_sessions() {
        Ok(store) => store_reported_in(store, record),
        Err(error) => Outcome::NotDone(error),
    }
}

fn store_reported_in(store: &SidecarStore, record: &RecoveryRecord) -> Outcome<()> {
    let recovery_path = match record
        .validate_identity(record.kind, &record.path)
        .and_then(|()| recovery_path(record.kind, &record.path))
    {
        Ok(recovery_path) => recovery_path,
        Err(error) => return Outcome::NotDone(error),
    };
    let budget = record_budget(record.authority.write_budget);
    let mut overflow = false;
    let published = store.publish_record(&recovery_path, AtomicWriteKind::Bytes, |sink| {
        write_record(sink, record, budget, &mut overflow)
    });
    match published {
        Outcome::Done(_) => Outcome::Done(()),
        // A feed that stopped at the budget fails before the rename.
        Outcome::NotDone(_) if overflow => {
            tracing::warn!(
                path = record.path,
                budget,
                "editor-session recovery record exceeds its budget; the older record stays"
            );
            Outcome::NotDone(ChanError::WriteTooLarge {
                kind: "editor-session recovery record",
                size: budget.saturating_add(1),
                limit: budget,
            })
        }
        Outcome::NotDone(error) => Outcome::NotDone(error),
        Outcome::Unknown(error) => Outcome::Unknown(error),
    }
}

/// Whether every document text within `write_budget` bytes is admitted
/// ([`admits`]) under that budget, read from the constants alone: where two
/// copies of such a text at JSON's worst escaping and the slack stay below
/// the reader's limit, [`record_budget`] is not clamped and holds them in any
/// shape. Past about 4 MiB of write budget it is clamped, and a text must be
/// counted.
pub(crate) fn admits_any_within(write_budget: u64) -> bool {
    write_budget
        .checked_mul(12)
        .and_then(|copies| copies.checked_add(RECORD_SLACK))
        .is_some_and(|bound| bound <= RECOVERY_RECORD_LIMIT)
}

/// Whether `record` serializes within [`record_budget`] of its write budget,
/// read without writing anything. A document's record is counted in its
/// worst shape ([`worst_frame`]): a write of it may carry a journal id, an
/// intent and a conflict, and above about 4 MiB of write budget the
/// record's limit is flat, so a record that fits without them by a few
/// bytes could not take them.
pub(crate) fn fits(record: &RecoveryRecord) -> bool {
    let budget = record_budget(record.authority.write_budget);
    if record.kind == RecoveryKind::Scene {
        let mut counter = SizeCounter { bytes: 0, budget };
        return serde_json::to_writer(&mut counter, record).is_ok();
    }
    document_fits(
        record,
        budget,
        &record.authority.content,
        &record.baseline.content,
    )
}

/// Whether a session may be built holding `text`, a document's: the record
/// of that text over itself, as both its authority and its baseline, fits
/// [`record_budget`] of `record`'s write budget in `record`'s worst shape
/// (its path and its conflict's id), as [`fits`] counts it. A session
/// holding an admitted text can always write its record, whatever the other
/// copy holds, as long as that copy is admitted too. Sized without writing
/// or copying anything.
pub(crate) fn admits(record: &RecoveryRecord, text: &str) -> bool {
    document_fits(
        record,
        record_budget(record.authority.write_budget),
        text,
        text,
    )
}

/// Whether a document's record in `record`'s worst shape ([`worst_frame`])
/// holding `authority` over `baseline` serializes within `budget`.
fn document_fits(record: &RecoveryRecord, budget: u64, authority: &str, baseline: &str) -> bool {
    // The frame holds both texts empty, two quotes each, which the texts'
    // own counts include again.
    let mut counter = SizeCounter {
        bytes: 0,
        budget: budget.saturating_add(4),
    };
    serde_json::to_writer(&mut counter, &worst_frame(record)).is_ok()
        && serde_json::to_writer(&mut counter, authority).is_ok()
        && serde_json::to_writer(&mut counter, baseline).is_ok()
}

/// A document's `record` in the shape whose serialization is the longest a
/// write of its texts can take, with both texts left empty: a journal id,
/// an intent and a conflict present, every number at its longest form and
/// the intent's guard at its longest spelling.
fn worst_frame(record: &RecoveryRecord) -> RecoveryRecord {
    let id = match &record.lifecycle {
        RecoveryState::Conflicted { conflict } if conflict.id.len() > WORST_CONFLICT_ID.len() => {
            conflict.id.clone()
        }
        _ => WORST_CONFLICT_ID.to_string(),
    };
    RecoveryRecord {
        format: record.format,
        kind: record.kind,
        path: record.path.clone(),
        authority: RecoveryAuthority {
            content: String::new(),
            version: u64::MAX,
            write_budget: u64::MAX,
            flushed_mtime_ns: Some(i64::MIN),
        },
        baseline: RecoveryBaseline {
            content: String::new(),
            content_hash: u64::MAX,
            mtime_ns: Some(i64::MIN),
            authority_version: u64::MAX,
        },
        lifecycle: RecoveryState::Conflicted {
            conflict: RecoveryConflict {
                id,
                baseline_version: u64::MAX,
                disk_version: u64::MAX,
                authority_version: u64::MAX,
                disk_mtime_ns: Some(i64::MIN),
            },
        },
        journal: Some("f".repeat(32)),
        intent: Some(Intent {
            version: u64::MAX,
            len: u64::MAX,
            sha256: "f".repeat(64),
            judged_upload: Some(JudgedUpload::Pending),
        }),
    }
}

/// Counts serialized bytes and fails past `budget`, so sizing a record that
/// does not fit stops at the budget.
struct SizeCounter {
    bytes: u64,
    budget: u64,
}

impl Write for SizeCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        if self.bytes > self.budget {
            return Err(io::Error::other(
                "editor-session recovery record over budget",
            ));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// JSON writes each escape separately. Coalesce those writes before the
// sink makes a system call for each of them.
const RECORD_BUFFER: usize = 64 * 1024;

/// Serialize one record under its byte budget. A budget overrun sets
/// `overflow` even if it is first detected by the final flush.
fn write_record(
    sink: &mut dyn AtomicWriteSink,
    record: &RecoveryRecord,
    budget: u64,
    overflow: &mut bool,
) -> Result<(), ChanError> {
    let mut buffered = io::BufWriter::with_capacity(
        RECORD_BUFFER,
        SinkWriter {
            sink,
            written: 0,
            budget,
            overflow,
        },
    );
    let written = serde_json::to_writer(&mut buffered, record)
        .map_err(io::Error::from)
        .and_then(|()| buffered.flush());
    // Drop would retry a failed write with the bytes still in the buffer.
    let (_writer, _unwritten) = buffered.into_parts();
    written.map_err(|error| ChanError::io_with_context(error, "serialize editor-session recovery"))
}

/// Feeds serialized bytes to the atomic writer and fails past `budget`; the
/// writer then discards its temporary, so a record that does not fit leaves
/// the target as it was.
struct SinkWriter<'a> {
    sink: &'a mut dyn AtomicWriteSink,
    written: u64,
    budget: u64,
    overflow: &'a mut bool,
}

impl Write for SinkWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written = self.written.saturating_add(bytes.len() as u64);
        if self.written > self.budget {
            *self.overflow = true;
            return Err(io::Error::other(
                "editor-session recovery record over budget",
            ));
        }
        self.sink.write_chunk(bytes).map_err(|error| {
            let kind = if matches!(error, ChanError::NotFound(_)) {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::Other
            };
            io::Error::new(kind, error.to_string())
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::sync::Arc<Workspace>,
    ) {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (config, root, workspace)
    }

    #[test]
    fn recovery_probes_leave_an_absent_editor_store_absent() {
        for kind in [RecoveryKind::Document, RecoveryKind::Scene] {
            let (_config, _root, workspace) = fixture();
            let root = &workspace.paths().editor_sessions;
            assert!(!root.try_exists().unwrap());
            assert!(list(&workspace, kind).unwrap().is_empty());
            assert!(
                !root.try_exists().unwrap(),
                "{kind:?} list created the store"
            );
            assert!(unusable(&workspace, kind).is_empty());
            assert!(
                !root.try_exists().unwrap(),
                "{kind:?} unusable created the store"
            );
            assert!(unsettled(&workspace, kind).is_empty());
            assert!(
                !root.try_exists().unwrap(),
                "{kind:?} unsettled created the store"
            );
            assert!(matches!(
                read(&workspace, kind, "a.md"),
                Ok(Stored::Missing)
            ));
            assert!(
                !root.try_exists().unwrap(),
                "{kind:?} read created the store"
            );
            assert!(load(&workspace, kind, "a.md").unwrap().record.is_none());
            assert!(
                !root.try_exists().unwrap(),
                "{kind:?} load created the store"
            );
            assert!(load(&workspace, kind, "../a.md").is_err());
            assert!(read(&workspace, kind, "../a.md").is_err());
        }
    }

    #[test]
    fn invalid_recovery_paths_are_refused_before_probing_an_unusable_store() {
        let (_config, _root, workspace) = fixture();
        let root = &workspace.paths().editor_sessions;
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        std::fs::write(root, b"not a directory").unwrap();
        assert!(existing_store(&workspace).is_err());
        for kind in [RecoveryKind::Document, RecoveryKind::Scene] {
            assert!(matches!(
                read(&workspace, kind, "../a"),
                Err(ChanError::PathEscape)
            ));
        }
    }

    fn record(
        authority: String,
        baseline: String,
        write_budget: u64,
        lifecycle: RecoveryState,
    ) -> RecoveryRecord {
        RecoveryRecord::new(
            RecoveryKind::Document,
            "a.md".into(),
            RecoveryAuthority {
                content: authority,
                version: 2,
                write_budget,
                flushed_mtime_ns: None,
            },
            RecoveryBaseline {
                content_hash: crate::disk_echo::content_hash(&baseline),
                content: baseline,
                mtime_ns: None,
                authority_version: 1,
            },
            lifecycle,
        )
    }

    fn write_raw(workspace: &Workspace, bytes: &[u8]) {
        let path = recovery_path(RecoveryKind::Document, "a.md").unwrap();
        workspace
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(&path, AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(bytes)
            })
            .unwrap();
    }

    /// A corrupt or incompatible record is no record to an attach, and is set
    /// aside rather than left where the session built from the file would
    /// remove or write over it; a second one at the path is set aside beside
    /// the first.
    #[test]
    fn corrupt_or_incompatible_record_is_set_aside() {
        let (_config, _root, workspace) = fixture();

        write_raw(&workspace, b"{not json");
        let Load {
            record: loaded,
            aside,
            ..
        } = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
        let [first] = <[UnusableRecord; 1]>::try_from(aside).expect("set aside");
        assert!(loaded.is_none());
        assert!(first.reason.contains("parse"), "{first:?}");
        assert_eq!(std::fs::read(&first.record).unwrap(), b"{not json");
        assert!(matches!(stored_file(&workspace), WorkspacePath::Missing));

        let mut incompatible = record(
            "authority".into(),
            "baseline".into(),
            1024,
            RecoveryState::Dirty,
        );
        incompatible.format = RECOVERY_FORMAT + 1;
        write_raw(&workspace, &serde_json::to_vec(&incompatible).unwrap());
        let Load {
            record: loaded,
            aside,
            ..
        } = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
        let [second] = <[UnusableRecord; 1]>::try_from(aside).expect("set aside");
        assert!(loaded.is_none());
        assert_ne!(first.record, second.record);
        assert!(second.reason.contains("format"), "{second:?}");
        assert_eq!(
            unusable(&workspace, RecoveryKind::Document)
                .into_iter()
                .map(|aside| (aside.path, aside.record, aside.reason))
                .collect::<Vec<_>>(),
            vec![
                ("a.md".to_string(), first.record, first.reason),
                ("a.md".to_string(), second.record, second.reason),
            ]
        );
        let unsettled = unsettled(&workspace, RecoveryKind::Document);
        assert_eq!(
            (unsettled.paths, unsettled.unusable.len()),
            (vec!["a.md".to_string()], 2)
        );
    }

    /// The scan of a wipe judges a drawing's record as the open and an
    /// attach do: a dirty record whose drawing does not parse is one this
    /// reader cannot use, set aside and named with where it is and why.
    #[test]
    fn the_scan_sets_aside_a_drawing_record_whose_drawing_does_not_parse() {
        let (_config, _root, workspace) = fixture();
        let mut bad = record(
            "{not a drawing".into(),
            "{also not a drawing".into(),
            1024,
            RecoveryState::Dirty,
        );
        bad.kind = RecoveryKind::Scene;
        bad.path = "bad.excalidraw".into();
        store(&workspace, &bad).unwrap();

        let found = unsettled(&workspace, RecoveryKind::Scene);
        let aside = workspace
            .paths()
            .editor_sessions
            .join("unusable/scenes/bad.excalidraw.json");
        assert_eq!(
            (
                found.paths,
                found
                    .unusable
                    .into_iter()
                    .map(|record| (record.path, record.record, record.reason))
                    .collect::<Vec<_>>(),
            ),
            (
                vec!["bad.excalidraw".to_string()],
                vec![(
                    "bad.excalidraw".to_string(),
                    aside.clone(),
                    UNREADABLE_DRAWING.to_string()
                )],
            )
        );
        assert!(aside.is_file());
    }

    /// A drawing's record this reader cannot use, whose move aside answers
    /// not found while the record is still at its name, as the move does
    /// where its destination's directory is gone at the rename: the load is
    /// refused and the record stays at its name, and the next load sets it
    /// aside. A record really absent needs no move: its set-aside goes on,
    /// with nothing set aside.
    #[test]
    fn a_drawings_move_aside_that_answers_not_found_refuses_the_load_and_leaves_the_record() {
        let (_config, _root, workspace) = fixture();
        let rel = recovery_path(RecoveryKind::Scene, "a.excalidraw").unwrap();
        let sessions = workspace.editor_sessions().unwrap();
        sessions
            .write_atomic_stream(&rel, AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"{not json")
            })
            .unwrap();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let armed = {
            let fired = std::sync::Arc::clone(&fired);
            move_faults::arm(sessions.root(), move || {
                fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(ChanError::NotFound(
                    "the destination's directory is gone".into(),
                ))
            })
        };
        let refused = load(&workspace, RecoveryKind::Scene, "a.excalidraw");
        drop(armed);
        assert!(
            refused.is_err(),
            "the load is refused: {:?}",
            refused.map(|load| (load.record.is_some(), load.aside))
        );
        assert_eq!(
            std::fs::read(sessions.root().join(&rel)).ok(),
            Some(b"{not json".to_vec()),
            "the record stays at its name"
        );
        assert_eq!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the fault fired"
        );

        let again = load(&workspace, RecoveryKind::Scene, "a.excalidraw").unwrap();
        assert!(again.record.is_none());
        assert_eq!(
            again
                .aside
                .into_iter()
                .map(|aside| aside.record)
                .collect::<Vec<_>>(),
            vec![sessions.root().join("unusable/scenes/a.excalidraw.json")]
        );
        assert!(
            set_aside(&workspace, RecoveryKind::Scene, "b.excalidraw", "parse")
                .unwrap()
                .is_empty(),
            "a record really absent is already gone"
        );
    }

    /// A record set aside always finds a name: one more past every name its
    /// path's earlier records hold, however many there are.
    #[test]
    fn a_record_set_aside_always_finds_a_name() {
        let (_config, _root, workspace) = fixture();
        let aside = workspace.paths().editor_sessions.join("unusable/documents");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(aside.join("a.md.json"), b"first").unwrap();
        for n in 2..=70 {
            std::fs::write(aside.join(format!("a.md.json~{n}")), b"earlier").unwrap();
        }
        write_raw(&workspace, b"{not json");
        let moved = set_aside(&workspace, RecoveryKind::Document, "a.md", "parse");
        assert_eq!(
            moved
                .ok()
                .and_then(|aside| aside.into_iter().next())
                .map(|record| record.record),
            Some(aside.join("a.md.json~71"))
        );
    }

    fn stored_file(workspace: &Workspace) -> WorkspacePath {
        workspace
            .editor_sessions()
            .unwrap()
            .classify(&recovery_path(RecoveryKind::Document, "a.md").unwrap())
            .unwrap()
    }

    /// A document's record that does not fit is refused and removes
    /// nothing: the record it would have replaced is the base a journal
    /// beside it replays over, so it stays byte for byte.
    #[test]
    fn a_document_record_over_its_budget_is_refused_and_leaves_the_older_record() {
        let (_config, _root, workspace) = fixture();
        let small = record("local".into(), "disk".into(), 1024, RecoveryState::Dirty);
        store(&workspace, &small).unwrap();
        let place = workspace
            .paths()
            .editor_sessions
            .join("v1/documents/a.md.json");
        let before = std::fs::read(&place).unwrap();

        // A baseline far past twelve times the budget: a legacy file the
        // session may only shrink.
        let large = record(
            "local".into(),
            "b".repeat(200_000),
            1024,
            RecoveryState::Dirty,
        );
        assert!(!fits(&large));
        assert!(matches!(
            store(&workspace, &large),
            Err(ChanError::WriteTooLarge { .. })
        ));
        assert!(matches!(
            store_reported(&workspace, &large),
            Outcome::NotDone(ChanError::WriteTooLarge { .. })
        ));
        assert_eq!(
            std::fs::read(&place).ok(),
            Some(before),
            "the older record stays byte for byte"
        );
    }

    /// A workspace whose transfer ceiling is `cap` bytes.
    fn fixture_with_transfer_cap(
        cap: u64,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::sync::Arc<Workspace>,
    ) {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let config_path = config.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!("workspaces = []\n[transfer]\nmax_bytes = {cap}\n"),
        )
        .unwrap();
        let library = chan_workspace::Library::open_at(config_path).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (config, root, workspace)
    }

    /// Under a transfer ceiling of 1024 bytes, a document's record of a
    /// 2048-byte text that both admission checks pass is published `Done`:
    /// the ceiling bounds transfers, not a record. A record over its own
    /// limit is still refused `NotDone` with nothing written, and an upload
    /// over the ceiling is still refused.
    #[test]
    fn a_record_is_bounded_by_its_own_limit_not_the_transfer_ceiling() {
        let (_config, _root, workspace) = fixture_with_transfer_cap(1024);
        let head = "h".repeat(2048);
        let admitted = record(
            head.clone(),
            head.clone(),
            chan_workspace::TEXT_WRITE_LIMIT,
            RecoveryState::Dirty,
        );
        assert!(fits(&admitted) && admits(&admitted, &head));

        let published = store_reported(&workspace, &admitted);

        assert!(matches!(published, Outcome::Done(())), "{published:?}");
        let loaded = load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .record
            .expect("the record");
        assert_eq!(loaded.authority.content, head);
        let documents = workspace.paths().editor_sessions.join("v1/documents");
        let before = std::fs::read(documents.join("a.md.json")).unwrap();
        let over = record(
            "local".into(),
            "b".repeat(200_000),
            1024,
            RecoveryState::Dirty,
        );
        assert!(!fits(&over));
        assert!(matches!(
            store_reported(&workspace, &over),
            Outcome::NotDone(ChanError::WriteTooLarge { .. })
        ));
        let names: Vec<String> = std::fs::read_dir(&documents)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.md.json"]);
        assert_eq!(std::fs::read(documents.join("a.md.json")).unwrap(), before);
        let refused = workspace
            .write_bytes("upload.bin", &[0u8; 2048])
            .unwrap_err();
        assert!(
            matches!(refused, ChanError::WriteTooLarge { limit: 1024, .. }),
            "{refused:?}"
        );
    }

    /// A guard is accepted only where it means something: `pending` in a
    /// record of unwritten text (dirty or conflicted) that names a journal,
    /// `held` in a conflicted record whose authority it names by version,
    /// length and SHA-256. Any other record is one this reader cannot use,
    /// at a write and at a read alike. An intent with no guard is accepted
    /// in a record of any lifecycle.
    #[test]
    fn a_guard_is_accepted_only_where_its_record_gives_it_meaning() {
        let id = || super::super::journal::new_id();
        let conflict = || RecoveryState::Conflicted {
            conflict: RecoveryConflict {
                id: "doc-1".into(),
                baseline_version: crate::disk_echo::content_hash("disk"),
                disk_version: 7,
                authority_version: 2,
                disk_mtime_ns: None,
            },
        };
        let with = |lifecycle: RecoveryState, journal: bool, intent: Intent| {
            let mut made = record("local".into(), "disk".into(), 1024, lifecycle);
            if journal {
                made = made.with_journal(id());
            }
            made.intent = Some(intent);
            made
        };
        let verdict = |made: &RecoveryRecord| {
            made.validate_identity(RecoveryKind::Document, "a.md")
                .map_err(|error| error.to_string())
        };
        let accepted = [
            (
                "pending, dirty",
                with(RecoveryState::Dirty, true, Intent::pending(2, "local")),
            ),
            (
                "pending, conflicted",
                with(conflict(), true, Intent::pending(2, "local")),
            ),
            (
                "pending below the head",
                with(RecoveryState::Dirty, true, Intent::pending(1, "loca")),
            ),
            (
                "held, conflicted",
                with(conflict(), true, Intent::held(2, "local")),
            ),
            (
                "plain, clean",
                with(RecoveryState::Clean, false, Intent::of(2, "local")),
            ),
        ];
        for (row, made) in &accepted {
            assert_eq!(verdict(made), Ok(()), "{row}");
        }
        let refused = [
            (
                "pending, clean",
                with(RecoveryState::Clean, true, Intent::pending(2, "local")),
            ),
            (
                "pending, removed",
                with(RecoveryState::Removed, true, Intent::pending(2, "local")),
            ),
            (
                "pending, no journal",
                with(RecoveryState::Dirty, false, Intent::pending(2, "local")),
            ),
            (
                "held, dirty",
                with(RecoveryState::Dirty, true, Intent::held(2, "local")),
            ),
            (
                "held, clean",
                with(RecoveryState::Clean, true, Intent::held(2, "local")),
            ),
            (
                "held, another text",
                with(conflict(), true, Intent::held(2, "other")),
            ),
            (
                "held, another version",
                with(conflict(), true, Intent::held(1, "local")),
            ),
            (
                "held, not bound",
                with(conflict(), true, Intent::held_unbound()),
            ),
        ];
        for (row, made) in &refused {
            let said = verdict(made).expect_err(row);
            let why = if row.starts_with("pending") {
                "editor-session recovery carries a guarded intent in a record that holds no \
                 unwritten text or names no journal"
            } else {
                "editor-session recovery carries a protected conflict's mark that does not name \
                 a conflicted record's authority"
            };
            assert!(said.ends_with(why), "{row}: {said}");
        }

        // At a write the record is not published, and at a read it is one
        // the reader cannot use.
        let (_config, _root, workspace) = fixture();
        let held_dirty = &refused[3].1;
        assert!(matches!(
            store_reported(&workspace, held_dirty),
            Outcome::NotDone(_)
        ));
        assert!(matches!(
            read(&workspace, RecoveryKind::Document, "a.md"),
            Ok(Stored::Missing)
        ));
        write_raw(&workspace, &serde_json::to_vec(held_dirty).unwrap());
        assert!(matches!(
            read(&workspace, RecoveryKind::Document, "a.md"),
            Ok(Stored::Unusable(_))
        ));
        let held = &accepted[3].1;
        assert!(matches!(
            store_reported(&workspace, held),
            Outcome::Done(())
        ));
        let Ok(Stored::Record(back)) = read(&workspace, RecoveryKind::Document, "a.md") else {
            panic!("the held record reads back");
        };
        assert_eq!(back.intent, Some(Intent::held(2, "local")));
    }

    /// The worst shape a record is admitted in carries the intent's guard at
    /// its longest spelling: a record that fits with a journal id, an intent
    /// with no guard and a conflict, each at its longest, by fewer bytes than
    /// the guard takes, is not admitted.
    #[test]
    fn the_worst_frame_counts_the_intents_guard_at_its_longest() {
        let size = |record: &RecoveryRecord| serde_json::to_vec(record).unwrap().len() as u64;
        let plain = record(String::new(), String::new(), 1024, RecoveryState::Dirty);
        let worst = worst_frame(&plain);
        let mut unguarded = worst.clone();
        let guard = unguarded
            .intent
            .as_mut()
            .and_then(|intent| intent.judged_upload.take());
        assert_eq!(guard, Some(JudgedUpload::Pending));
        let spelled = r#","judged_upload":"pending""#.len() as u64;
        assert_eq!(size(&worst), size(&unguarded) + spelled);
        assert!(
            r#""pending""#.len() > r#""held""#.len(),
            "pending is the longer spelling"
        );

        // Two copies of a text that fill the budget of the frame with no
        // guard to the byte, or one short of it, each between its quotes: with
        // the guard counted they do not fit.
        let write_budget = 8 * 1024 * 1024;
        let limit = record_budget(write_budget);
        let room = limit + 4 - size(&unguarded) - 4;
        let text = "a".repeat((room / 2) as usize);
        let sized = record(text.clone(), text, write_budget, RecoveryState::Dirty);
        let mut counter = SizeCounter {
            bytes: 0,
            budget: limit + 4,
        };
        assert!(
            serde_json::to_writer(&mut counter, &unguarded).is_ok()
                && serde_json::to_writer(&mut counter, &sized.authority.content).is_ok()
                && serde_json::to_writer(&mut counter, &sized.baseline.content).is_ok(),
            "the record fits its budget in the worst shape with no guard"
        );
        assert!(!fits(&sized), "and not with the guard counted");
    }

    /// A record an older release wrote, with neither a journal id nor an
    /// intent, loads as it did.
    #[test]
    fn a_record_an_older_release_wrote_loads_without_a_journal() {
        let (_config, _root, workspace) = fixture();
        write_raw(
            &workspace,
            br#"{"format":1,"kind":"document","path":"a.md","authority":"local","authority_version":2,"write_budget":1024,"flushed_mtime_ns":null,"baseline":{"content":"disk","content_hash":14574953958323751556,"mtime_ns":null,"authority_version":1},"lifecycle":{"state":"dirty"}}"#,
        );
        let loaded = load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .record
            .expect("the record");
        assert_eq!(
            (
                loaded.authority.content.as_str(),
                loaded.journal,
                loaded.intent
            ),
            ("local", None, None)
        );
    }

    /// A document path whose last name is `len` bytes.
    fn named_by(len: usize) -> String {
        format!("{}.md", "n".repeat(len - 3))
    }

    /// Write a dirty record of `path` as an older release wrote it, naming
    /// no journal.
    fn write_older(workspace: &Workspace, path: &str) {
        let bytes = format!(
            r#"{{"format":1,"kind":"document","path":"{path}","authority":"local","authority_version":2,"write_budget":1024,"flushed_mtime_ns":null,"baseline":{{"content":"disk","content_hash":14574953958323751556,"mtime_ns":null,"authority_version":1}},"lifecycle":{{"state":"dirty"}}}}"#
        );
        workspace
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(
                &recovery_path(RecoveryKind::Document, path).unwrap(),
                AtomicWriteKind::Bytes,
                |sink| sink.write_chunk(bytes.as_bytes()),
            )
            .unwrap();
    }

    /// A record an older release wrote, naming no journal, loads where its
    /// journal's name is longer than the file system takes and its own name
    /// is not: a name the file system refuses as too long holds no journal.
    #[test]
    fn a_record_an_older_release_wrote_loads_where_its_journals_name_is_too_long() {
        let (_config, _root, workspace) = fixture();
        for len in [247, 248, 250] {
            let path = named_by(len);
            write_older(&workspace, &path);
            let journal = workspace
                .paths()
                .editor_sessions
                .join(journal_path(&path).unwrap());
            let looked = std::fs::symlink_metadata(&journal).map(|_| ());
            let refused = if len > 247 {
                io::ErrorKind::InvalidFilename
            } else {
                io::ErrorKind::NotFound
            };
            assert!(
                matches!(&looked, Err(error) if error.kind() == refused),
                "{len}: {looked:?}"
            );
            let loaded = load(&workspace, RecoveryKind::Document, &path);
            assert!(
                matches!(
                    &loaded,
                    Ok(Load { record: Some(record), head: None, .. })
                        if record.authority.content == "local" && record.journal.is_none()
                ),
                "{len}: the record loads: {loaded:?}"
            );
        }
    }

    /// Where a document's journal's name is longer than the file system
    /// takes, the journal's removal and the pair's are `Done` and leave
    /// nothing, and a creation of the journal is `NotDone`, so its writer
    /// keeps a whole record instead.
    #[test]
    fn a_journal_name_too_long_for_the_file_system_removes_as_done_and_creates_nothing() {
        let (_config, _root, workspace) = fixture();
        let path = named_by(248);
        write_older(&workspace, &path);
        let store = workspace.editor_sessions().unwrap();
        let made = store.create_exclusive(&journal_path(&path).unwrap(), b"journal");
        assert!(matches!(made, Outcome::NotDone(_)), "{made:?}");
        let removed = remove_document_journal(&workspace, &path);
        assert!(
            matches!(removed, Outcome::Done(())),
            "the journal's removal is done: {removed:?}"
        );
        let removed = remove_pair(&workspace, &path);
        assert!(
            matches!(removed, Outcome::Done(())),
            "the pair's removal is done: {removed:?}"
        );
        let documents = workspace.paths().editor_sessions.join("v1/documents");
        assert_eq!(
            std::fs::read_dir(&documents).unwrap().count(),
            0,
            "nothing is left"
        );
    }

    /// A permission error at the look of a document's journal's name
    /// refuses the load and leaves the record, whatever the name's length:
    /// only a name the file system refuses as too long holds no journal.
    #[test]
    fn a_permission_error_at_a_journals_name_refuses_the_load() {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let (_config, _root, workspace) = fixture();
        for len in [247, 248] {
            let path = named_by(len);
            write_older(&workspace, &path);
            let root = workspace.editor_sessions().unwrap().root().to_path_buf();
            let journal = journal_path(&path).unwrap();
            let fired = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&fired);
            let guard = stages::observe(move |at, rel, stage| {
                if at == root.as_path() && rel == journal && stage == Stage::ReadLook {
                    seen.fetch_add(1, Ordering::SeqCst);
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                Ok(())
            });
            let refused = load(&workspace, RecoveryKind::Document, &path);
            drop(guard);
            assert!(fired.load(Ordering::SeqCst) > 0, "{len}: the hook fired");
            assert!(refused.is_err(), "{len}: the load is refused: {refused:?}");
            let record = workspace
                .paths()
                .editor_sessions
                .join(recovery_path(RecoveryKind::Document, &path).unwrap());
            assert!(record.is_file(), "{len}: the record stays");
        }
    }

    /// A document's record with a journal id and an intent writes both and
    /// reads them back; a drawing's record is written without either, and
    /// one that would carry a journal is refused.
    #[test]
    fn a_documents_journal_and_intent_round_trip_and_a_drawings_record_has_neither() {
        let (_config, _root, workspace) = fixture();
        let id = super::super::journal::new_id();
        let intent = Intent::of(3, "local");
        let mut written = record("local".into(), "disk".into(), 1024, RecoveryState::Dirty)
            .with_journal(id.clone());
        written.intent = Some(intent.clone());
        store(&workspace, &written).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                workspace
                    .paths()
                    .editor_sessions
                    .join("v1/documents/a.md.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(raw["journal"], serde_json::json!(id));
        assert_eq!(raw["intent"]["version"], serde_json::json!(3));
        let loaded = load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .record
            .expect("the record");
        assert_eq!((loaded.journal, loaded.intent), (Some(id), Some(intent)));

        let mut scene = record("{}".into(), "{}".into(), 1024, RecoveryState::Dirty);
        scene.kind = RecoveryKind::Scene;
        scene.path = "a.excalidraw".into();
        store(&workspace, &scene).unwrap();
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                workspace
                    .paths()
                    .editor_sessions
                    .join("v1/scenes/a.excalidraw.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(raw.get("journal").is_none() && raw.get("intent").is_none());
        assert!(store(&workspace, &scene.with_journal("0".repeat(32))).is_err());
    }

    /// A drawing's record that does not fit is refused, and the record it
    /// would have replaced is removed: what the store keeps for the path is
    /// then nothing, never an older state of it.
    #[test]
    fn a_drawing_record_over_its_budget_is_refused_and_removes_the_older_record() {
        let (_config, _root, workspace) = fixture();
        let scene = |baseline: String| {
            let mut record = record("{}".into(), baseline, 1024, RecoveryState::Dirty);
            record.kind = RecoveryKind::Scene;
            record.path = "a.excalidraw".into();
            record
        };
        store(&workspace, &scene("{}".into())).unwrap();
        let place = workspace
            .paths()
            .editor_sessions
            .join("v1/scenes/a.excalidraw.json");
        assert!(place.is_file());
        let large = scene("b".repeat(200_000));
        assert!(!fits(&large));
        assert!(matches!(
            store(&workspace, &large),
            Err(ChanError::WriteTooLarge { .. })
        ));
        assert!(
            !place.exists(),
            "no older record and no skipped marker stays behind"
        );
    }

    /// A sink that keeps every chunk it is handed, counts every call, and
    /// fails the `fail_at`th call, counted from one, and every call after
    /// it, with `NotFound` where `not_found` is set and an I/O error
    /// otherwise.
    #[derive(Default)]
    struct ChunkSink {
        chunks: Vec<Vec<u8>>,
        calls: usize,
        fail_at: Option<usize>,
        not_found: bool,
    }

    impl AtomicWriteSink for ChunkSink {
        fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), ChanError> {
            self.calls += 1;
            if self.fail_at.is_some_and(|at| self.calls >= at) {
                return Err(if self.not_found {
                    ChanError::NotFound("the sink's file is gone".into())
                } else {
                    ChanError::Io("the sink cannot write".into())
                });
            }
            self.chunks.push(chunk.to_vec());
            Ok(())
        }

        fn bytes_written(&self) -> u64 {
            self.chunks.iter().map(|chunk| chunk.len() as u64).sum()
        }

        fn limit(&self) -> u64 {
            u64::MAX
        }
    }

    impl ChunkSink {
        fn bytes(&self) -> Vec<u8> {
            self.chunks.concat()
        }
    }

    /// Feed `record` to `sink` under its own budget, answering what the
    /// feed answered and whether it overflowed.
    fn feed(sink: &mut ChunkSink, record: &RecoveryRecord) -> (Result<(), ChanError>, bool) {
        let mut overflow = false;
        let fed = write_record(
            sink,
            record,
            record_budget(record.authority.write_budget),
            &mut overflow,
        );
        (fed, overflow)
    }

    /// `n` short lines, each of which JSON writes with an escape.
    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n")).collect()
    }

    /// A document's record holding `text` as both of its copies.
    fn twice(text: String) -> RecoveryRecord {
        record(
            text.clone(),
            text,
            chan_workspace::TEXT_WRITE_LIMIT,
            RecoveryState::Dirty,
        )
    }

    /// A record whose texts hold many short lines reaches its sink a
    /// buffer at a time, not in a call for each run of a string and each
    /// escape.
    #[test]
    fn a_record_reaches_its_sink_in_chunks_of_the_buffer() {
        let n = 20_000;
        let written = twice(lines(n));
        let bytes = serde_json::to_vec(&written).unwrap().len();
        let mut sink = ChunkSink::default();

        let (fed, overflow) = feed(&mut sink, &written);

        assert!(fed.is_ok() && !overflow, "{fed:?}");
        let bound = bytes.div_ceil(65_536) + 2;
        assert!(
            sink.chunks.len() <= bound,
            "{} chunks for {bytes} bytes of a record of {n} lines, at most {bound}",
            sink.chunks.len()
        );
        assert_eq!(sink.bytes().len(), bytes);
    }

    /// The serialized text includes escapes and a four-byte character
    /// straddling the first 64 KiB. Even a split there is valid for the
    /// sidecar's streaming UTF-8 check.
    #[test]
    fn a_record_reaches_its_sink_as_its_serialization_byte_for_byte() {
        let (_config, _root, workspace) = fixture();
        let unit = "a\n\"q\"\\\u{1}\u{1f}\t\r\u{e9}\u{20ac}\u{1f600}z ";
        for repeats in [40, 1_000, 20_000] {
            let mut written = record(
                format!("\u{1f600}{}", unit.repeat(repeats)),
                "disk".into(),
                chan_workspace::TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            if repeats > 40 {
                let json = serde_json::to_string(&written).unwrap();
                let pad = 65_534 - json.find('\u{1f600}').unwrap();
                written.authority.content.insert_str(0, &"p".repeat(pad));
            }
            let expected = serde_json::to_vec(&written).unwrap();
            let mut sink = ChunkSink::default();

            let (fed, overflow) = feed(&mut sink, &written);

            assert!(fed.is_ok() && !overflow, "{repeats}: {fed:?}");
            assert!(
                sink.bytes() == expected,
                "{repeats}: serialized bytes differ"
            );
            if repeats == 40 {
                assert!(expected.len() < 65_536);
                continue;
            }
            assert_eq!(&expected[65_534..65_538], "\u{1f600}".as_bytes());
            let path = recovery_path(written.kind, &written.path).unwrap();
            workspace
                .editor_sessions()
                .unwrap()
                .write_atomic_stream(&path, AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(&expected[..65_536])?;
                    sink.write_chunk(&expected[65_536..])
                })
                .unwrap();
            let loaded = load(&workspace, written.kind, &written.path)
                .unwrap()
                .record
                .unwrap();
            assert!(serde_json::to_vec(&loaded).unwrap() == expected);
        }
    }

    /// Pad the baseline close to `target`, then pad the authority to the
    /// exact length since changing it leaves the baseline hash untouched.
    fn sized(kind: RecoveryKind, target: usize) -> RecoveryRecord {
        let make = |baseline: usize, authority: usize| {
            let mut made = record(
                format!(
                    "\u{e9}\u{20ac}\u{1f600} \"q\" \\ \u{1}\n{}",
                    "a".repeat(authority)
                ),
                "b".repeat(baseline),
                1024,
                RecoveryState::Dirty,
            );
            if kind == RecoveryKind::Scene {
                made.kind = RecoveryKind::Scene;
                made.path = "a.excalidraw".into();
            }
            made
        };
        let len = |made: &RecoveryRecord| serde_json::to_vec(made).unwrap().len();
        let baseline = target - len(&make(0, 0)) - 300;
        let short = len(&make(baseline, 0));
        let made = make(baseline, target - short);
        assert_eq!(len(&made), target, "the record is exactly its size");
        made
    }

    /// A document's older record may have a journal beside it and must
    /// survive overflow. A drawing's older record must be removed.
    #[test]
    fn a_record_at_its_budget_is_published_and_one_past_it_publishes_nothing() {
        let (_config, _root, workspace) = fixture();
        let budget = record_budget(1024);
        let documents = workspace.paths().editor_sessions.join("v1/documents");
        let place = documents.join("a.md.json");
        for size in [budget - 1, budget] {
            let fits = sized(RecoveryKind::Document, size as usize);
            assert!(matches!(
                store_reported(&workspace, &fits),
                Outcome::Done(())
            ));
            let expected = serde_json::to_vec(&fits).unwrap();
            assert!(std::fs::read(&place).unwrap() == expected);
            let loaded = load(&workspace, fits.kind, &fits.path)
                .unwrap()
                .record
                .unwrap();
            assert!(serde_json::to_vec(&loaded).unwrap() == expected);
        }
        let before = std::fs::read(&place).unwrap();
        // One byte overflows at the flush, a larger excess during serialization.
        for over in [budget + 1, budget + 70_000] {
            let large = sized(RecoveryKind::Document, over as usize);
            let answered = store_reported(&workspace, &large);
            assert!(
                matches!(
                    answered,
                    Outcome::NotDone(ChanError::WriteTooLarge { size, limit, .. })
                        if size == budget + 1 && limit == budget
                ),
                "{over}: {answered:?}"
            );
            assert!(matches!(
                store(&workspace, &large),
                Err(ChanError::WriteTooLarge { .. })
            ));
            assert_eq!(std::fs::read(&place).unwrap(), before, "{over}");
            assert_eq!(std::fs::read_dir(&documents).unwrap().count(), 1, "{over}");
        }

        let scenes = workspace.paths().editor_sessions.join("v1/scenes");
        let place = scenes.join("a.excalidraw.json");
        for (size, over) in [(budget - 1, budget + 1), (budget, budget + 70_000)] {
            let fits = sized(RecoveryKind::Scene, size as usize);
            store(&workspace, &fits).unwrap();
            let expected = serde_json::to_vec(&fits).unwrap();
            assert!(std::fs::read(&place).unwrap() == expected);
            let loaded = load(&workspace, fits.kind, &fits.path)
                .unwrap()
                .record
                .unwrap();
            assert!(serde_json::to_vec(&loaded).unwrap() == expected);
            let large = sized(RecoveryKind::Scene, over as usize);
            let answered = store(&workspace, &large);
            assert!(
                matches!(
                    answered,
                    Err(ChanError::WriteTooLarge { size, limit, .. })
                        if size == budget + 1 && limit == budget
                ),
                "{over}: {answered:?}"
            );
            assert!(!place.exists(), "{over}: the earlier record is removed");
            let left = match std::fs::read_dir(&scenes) {
                Ok(entries) => entries.count(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => panic!("list scenes: {error}"),
            };
            assert_eq!(left, 0, "{over}: nothing is left");
        }
    }

    /// A sink that fails on its first call, on a call in the middle, or on
    /// the last, which the final flush makes, fails the feed with the
    /// sink's error kind, and is called no more after the failing call.
    #[test]
    fn a_failing_sink_fails_the_record_and_is_called_no_more() {
        let written = twice(lines(20_000));
        let mut whole = ChunkSink::default();
        assert!(feed(&mut whole, &written).0.is_ok());
        let calls = whole.chunks.len();
        assert!(calls >= 3, "{calls}");
        for at in [1, calls / 2, calls] {
            for not_found in [false, true] {
                let mut sink = ChunkSink {
                    fail_at: Some(at),
                    not_found,
                    ..ChunkSink::default()
                };
                let (fed, overflow) = feed(&mut sink, &written);
                assert!(
                    matches!(
                        (&fed, not_found),
                        (Err(ChanError::NotFound(_)), true) | (Err(ChanError::Io(_)), false)
                    ),
                    "{at}/{not_found}: {fed:?}"
                );
                assert!(!overflow, "{at}/{not_found}");
                assert_eq!(
                    sink.calls, at,
                    "{at}/{not_found}: no call after the failing one"
                );
            }
        }
    }

    /// A record smaller than the buffer reaches its sink whole, in one or
    /// two chunks.
    #[test]
    fn a_record_smaller_than_the_buffer_reaches_its_sink_whole() {
        let written = record("local".into(), "disk".into(), 1024, RecoveryState::Dirty);
        let mut sink = ChunkSink::default();

        let (fed, overflow) = feed(&mut sink, &written);

        assert!(fed.is_ok() && !overflow, "{fed:?}");
        assert!(
            (1..=2).contains(&sink.chunks.len()),
            "{} chunks",
            sink.chunks.len()
        );
        assert_eq!(sink.bytes(), serde_json::to_vec(&written).unwrap());
    }

    #[test]
    fn a_document_past_half_the_write_limit_keeps_its_record() {
        let (_config, _root, workspace) = fixture();
        let large = record(
            "a".repeat(1_100_000),
            "b".repeat(1_100_000),
            chan_workspace::TEXT_WRITE_LIMIT,
            RecoveryState::Dirty,
        );
        assert!(fits(&large));
        store(&workspace, &large).unwrap();
        let loaded = load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .record
            .expect("the record");
        assert_eq!(loaded.authority.content.len(), 1_100_000);
    }

    /// Two copies of a text at the write limit, every byte a control
    /// character JSON writes as six: the worst record the budget must hold.
    #[test]
    fn the_record_budget_holds_two_copies_at_the_worst_escaping() {
        let (_config, _root, workspace) = fixture();
        let limit = chan_workspace::TEXT_WRITE_LIMIT;
        let text = "\u{1}".repeat(limit as usize);
        let worst = record(text.clone(), text, limit, RecoveryState::Dirty);
        assert!(fits(&worst));
        store(&workspace, &worst).unwrap();
        assert!(load(&workspace, RecoveryKind::Document, "a.md")
            .unwrap()
            .record
            .is_some());
    }

    #[test]
    fn an_older_skipped_marker_reads_as_no_record() {
        let (_config, _root, workspace) = fixture();
        write_raw(
            &workspace,
            br#"{"format":1,"kind":"document","path":"a.md","skipped":true}"#,
        );
        assert!(matches!(
            load(&workspace, RecoveryKind::Document, "a.md").unwrap(),
            Load {
                record: None,
                skipped: true,
                ..
            }
        ));
        assert!(matches!(
            read(&workspace, RecoveryKind::Document, "a.md").unwrap(),
            Stored::Skipped
        ));
        assert_eq!(
            list(&workspace, RecoveryKind::Document).unwrap(),
            vec!["a.md".to_string()]
        );
        remove(&workspace, RecoveryKind::Document, "a.md").unwrap();
        assert!(list(&workspace, RecoveryKind::Document).unwrap().is_empty());
    }

    /// A document record whose baseline holds a carriage return, its hash of
    /// those raw bytes, is one the loader cannot use (it hashes the baseline
    /// with its line ends normalized, as every baseline chan writes is): it
    /// is set aside at first sight, so no attach fails on it and a wipe's
    /// refusal names where it is.
    #[test]
    fn a_record_whose_baseline_holds_a_carriage_return_is_set_aside() {
        let (_config, _root, workspace) = fixture();
        let crlf = "line one\r\nline two\r\n".to_string();
        let mut raw = record(
            "line one\nline two\nmore\n".into(),
            crlf.clone(),
            1024,
            RecoveryState::Dirty,
        );
        raw.baseline.content_hash = crate::disk_echo::content_hash(&crlf);
        write_raw(&workspace, &serde_json::to_vec(&raw).unwrap());
        let Load {
            record: loaded,
            aside,
            ..
        } = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
        assert!(
            loaded.is_none(),
            "an attach would build its session from a record the loader refuses"
        );
        let [aside] = <[UnusableRecord; 1]>::try_from(aside).expect("set aside");
        assert!(aside.reason.contains("hash"), "{aside:?}");
        assert!(aside.record.is_file());
    }

    /// The workspace paths a guard's refusal names: a record set aside
    /// under a numbered name is its path's, and a part of the store is
    /// matched to a record directory only at a `/`.
    #[test]
    fn held_paths_reads_numbered_set_aside_names_and_matches_directories_at_a_slash() {
        assert_eq!(
            held_paths(
                &["unusable/documents/a.md.json~2".to_string()],
                &[
                    "unusable/documents/b.md.json~3".to_string(),
                    "v1/documents_extra/c.md.json".to_string(),
                ],
            ),
            vec![
                "a.md".to_string(),
                "b.md".to_string(),
                "v1/documents_extra/c.md.json".to_string(),
            ]
        );
    }

    fn strings(files: &[&str]) -> Vec<String> {
        files.iter().map(|file| file.to_string()).collect()
    }

    /// A document whose record and journal the guard holds back is one
    /// path, and so is one whose journal alone it holds back, or whose
    /// files it holds both in use and set aside. A journal's name under
    /// another directory spells no known file and is named as it is.
    #[test]
    fn held_paths_names_a_document_with_a_record_and_a_journal_once() {
        let cases = [
            strings(&["v1/documents/a.md.journal", "v1/documents/a.md.json"]),
            strings(&["v1/documents/a.md.journal"]),
            strings(&[
                "unusable/documents/a.md.journal",
                "unusable/documents/a.md.json",
                "v1/documents/a.md.journal",
                "v1/documents/a.md.json",
            ]),
        ];
        for records in cases {
            assert_eq!(held_paths(&records, &[]), strings(&["a.md"]), "{records:?}");
        }
        assert_eq!(
            held_paths(
                &strings(&[
                    "v1/documents/d/b.md.journal",
                    "v1/documents/d/b.md.json",
                    "v1/scenes/c.excalidraw.journal",
                ]),
                &[],
            ),
            strings(&["d/b.md", "v1/scenes/c.excalidraw.journal"])
        );
    }

    /// A document whose record the listing read and whose journal it could
    /// not is one path, and a journal the listing could not read, alone, is
    /// named by its document's path: every name in the live documents
    /// directory is its document's, an unreadable entry's included.
    #[test]
    fn held_paths_names_a_document_whose_journal_cannot_be_read_once() {
        assert_eq!(
            held_paths(
                &strings(&["v1/documents/a.md.json"]),
                &strings(&["v1/documents/a.md.journal"]),
            ),
            strings(&["a.md"])
        );
        assert_eq!(
            held_paths(&[], &strings(&["v1/documents/d/b.md.journal"])),
            strings(&["d/b.md"])
        );
    }

    /// A document's record and journal set aside, numbered or not, are one
    /// path.
    #[test]
    fn held_paths_names_a_set_aside_pair_once() {
        for records in [
            strings(&[
                "unusable/documents/a.md.journal",
                "unusable/documents/a.md.json",
            ]),
            strings(&[
                "unusable/documents/a.md.journal",
                "unusable/documents/a.md.journal~2",
                "unusable/documents/a.md.json",
                "unusable/documents/a.md.json~2",
            ]),
        ] {
            assert_eq!(held_paths(&records, &[]), strings(&["a.md"]), "{records:?}");
        }
    }

    /// A journal with no record beside it whose framing is damaged, a frame
    /// in the middle failing its check, holds a wipe back, and the refusal
    /// names it once, by its document's path.
    #[test]
    fn held_paths_names_a_lone_damaged_journal_by_its_documents_path() {
        use self::pair::{put, sessions};
        use chan_workspace::journal_frames::{frame, walk, MAGIC};
        let mut bytes = MAGIC.to_vec();
        let middle = bytes.len() + frame(b"one").unwrap().len();
        for payload in [&b"one"[..], b"two", b"three"] {
            bytes.extend(frame(payload).unwrap());
        }
        // The middle frame's last payload byte.
        let at = middle + frame(b"two").unwrap().len() - 1;
        bytes[at] ^= 0xff;
        assert_eq!(walk(&bytes).end, End::Damaged);
        let (_config, _root, workspace) = fixture();
        put(&workspace, None, Some(&bytes));

        let refused = chan_workspace::sidecar_store::refuse_over_unsaved_text(
            sessions(&workspace).root(),
            None,
        );
        let Err(ChanError::UnsavedRecoveryText {
            records,
            unreadable,
            ..
        }) = &refused
        else {
            panic!("the guard does not hold the wipe back: {refused:?}");
        };
        assert_eq!(*records, strings(&["v1/documents/a.md.journal"]));
        assert_eq!(held_paths(records, unreadable), strings(&["a.md"]));
    }

    #[test]
    fn conflicted_record_does_not_serialize_a_third_full_content_copy() {
        let conflict = RecoveryConflict {
            id: "doc-1".into(),
            baseline_version: 1,
            disk_version: 2,
            authority_version: 2,
            disk_mtime_ns: None,
        };
        let value = serde_json::to_value(record(
            "authority".into(),
            "baseline".into(),
            1024,
            RecoveryState::Conflicted { conflict },
        ))
        .unwrap();
        assert!(
            value["lifecycle"]["conflict"].get("disk_content").is_none(),
            "live disk content is reconstructed from disk and must not be persisted"
        );
    }

    mod pair {
        use super::super::*;
        use super::{fixture, record};
        use crate::path_gate::doc_sessions::changes::{replace_diff, Effect, UpdateJson};
        use chan_workspace::sidecar_store::stages::{self, Stage};
        use std::path::Path;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        pub(super) const ID: &str = "0123456789abcdef0123456789abcdef";
        const OTHER: &str = "fedcba9876543210fedcba9876543210";
        pub(super) const TEXTS: [&str; 3] = ["one\n", "one\ntwo\n", "one\ntwo\nthree\n"];

        /// A dirty record of `a.md` at version 2 holding `""`, naming
        /// `journal`.
        pub(super) fn named(journal: Option<&str>) -> RecoveryRecord {
            let mut written = record(String::new(), "disk".into(), 1 << 20, RecoveryState::Dirty);
            written.journal = journal.map(str::to_string);
            written
        }

        /// A journal named `id` over `""` at version 2, one batch for each of
        /// `texts`, the text it makes, and where each frame starts.
        pub(super) fn journal_over(id: &str, texts: &[&str]) -> (Vec<u8>, Vec<usize>) {
            let mut bytes = journal::start(id, 2).unwrap();
            let mut starts = Vec::new();
            let mut previous = "";
            for (n, next) in texts.iter().enumerate() {
                starts.push(bytes.len());
                let update = UpdateJson {
                    client_id: format!("peer{n}"),
                    changes: replace_diff(previous, next),
                };
                bytes.extend(journal::batch_frame(2 + n as u64, &[update], next).unwrap());
                previous = next;
            }
            (bytes, starts)
        }

        pub(super) fn sessions(workspace: &Workspace) -> &SidecarStore {
            workspace.editor_sessions().unwrap()
        }

        /// Put `record` and `journal`, each where given, as their writers do.
        pub(super) fn put(
            workspace: &Workspace,
            record: Option<&RecoveryRecord>,
            journal: Option<&[u8]>,
        ) {
            if let Some(record) = record {
                assert!(matches!(
                    store_reported(workspace, record),
                    Outcome::Done(())
                ));
            }
            if let Some(bytes) = journal {
                let made = sessions(workspace).create_exclusive("v1/documents/a.md.journal", bytes);
                assert!(matches!(made, Outcome::Done(_)), "{made:?}");
            }
        }

        pub(super) fn live(workspace: &Workspace, file: &str) -> Option<Vec<u8>> {
            std::fs::read(
                sessions(workspace)
                    .root()
                    .join(format!("v1/documents/a.md.{file}")),
            )
            .ok()
        }

        /// Every file set aside for documents, by name, with its bytes.
        pub(super) fn set_aside_files(root: &Path) -> Vec<(String, Vec<u8>)> {
            let dir = root.join("unusable/documents");
            let mut files: Vec<(String, Vec<u8>)> = match std::fs::read_dir(&dir) {
                Ok(entries) => entries
                    .map(|entry| {
                        let entry = entry.unwrap();
                        (
                            entry.file_name().to_string_lossy().into_owned(),
                            std::fs::read(entry.path()).unwrap(),
                        )
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            files.sort();
            files
        }

        fn loaded(workspace: &Workspace) -> Load {
            load(workspace, RecoveryKind::Document, "a.md").unwrap()
        }

        fn head_text(load: &Load) -> Option<&str> {
            match &load.head.as_ref()?.text {
                Effect::Changed(applied) => Some(applied.text.as_str()),
                Effect::Unchanged => Some(""),
            }
        }

        /// A journal of another id beside a record, whole or torn, is void:
        /// it is removed once the record is read and judged usable, and the
        /// record loads alone; nothing is copied.
        #[test]
        fn a_journal_of_another_id_whole_or_torn_is_removed_and_the_record_loads_alone() {
            let (whole, starts) = journal_over(OTHER, &TEXTS);
            let torn = whole[..starts[2] + 5].to_vec();
            for bytes in [whole, torn] {
                let (_config, _root, workspace) = fixture();
                put(&workspace, Some(&named(Some(ID))), Some(&bytes));
                let record = live(&workspace, "json");
                let load = loaded(&workspace);
                assert_eq!(
                    load.record.and_then(|record| record.journal),
                    Some(ID.to_string())
                );
                assert!(load.head.is_none() && load.aside.is_empty());
                assert_eq!(live(&workspace, "json"), record, "the record stays");
                assert_eq!(live(&workspace, "journal"), None, "the void journal goes");
                assert!(set_aside_files(sessions(&workspace).root()).is_empty());
            }
        }

        /// A journal alone, whole with batches or torn, is void whatever its
        /// payloads say: removed, nothing loaded, nothing copied.
        #[test]
        fn a_journal_alone_whole_or_torn_is_void_and_removed() {
            let (whole, starts) = journal_over(ID, &TEXTS);
            let torn = whole[..starts[1] + 3].to_vec();
            for bytes in [whole, torn] {
                let (_config, _root, workspace) = fixture();
                put(&workspace, None, Some(&bytes));
                let load = loaded(&workspace);
                assert!(load.record.is_none() && load.head.is_none() && load.aside.is_empty());
                assert_eq!(live(&workspace, "journal"), None);
                assert!(set_aside_files(sessions(&workspace).root()).is_empty());
            }
        }

        /// A damaged journal of another id beside a record is preserved, a
        /// copy of exactly its bytes, then removed, never replayed; the
        /// record loads alone.
        #[test]
        fn a_damaged_journal_of_another_id_is_preserved_then_removed() {
            let (_config, _root, workspace) = fixture();
            let (mut bytes, starts) = journal_over(OTHER, &TEXTS);
            bytes[starts[1] + 14] ^= 0x01;
            put(&workspace, Some(&named(Some(ID))), Some(&bytes));
            let record = live(&workspace, "json");
            let load = loaded(&workspace);
            assert!(load.record.is_some() && load.head.is_none());
            assert_eq!(load.aside.len(), 1);
            assert_eq!(
                set_aside_files(sessions(&workspace).root()),
                vec![("a.md.journal".to_string(), bytes)]
            );
            assert_eq!(live(&workspace, "json"), record);
            assert_eq!(live(&workspace, "journal"), None);
        }

        /// Fail the strict read of `rel` in `workspace`'s store, counting
        /// the failures.
        fn fail_read(
            workspace: &Workspace,
            rel: &'static str,
        ) -> (stages::Observing, Arc<AtomicUsize>) {
            let root = sessions(workspace).root().to_path_buf();
            let fired = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&fired);
            let guard = stages::observe(move |at, path, stage| {
                if at == root.as_path() && path == rel && stage == Stage::ReadOpen {
                    seen.fetch_add(1, Ordering::SeqCst);
                    return Err(std::io::Error::other("injected read failure"));
                }
                Ok(())
            });
            (guard, fired)
        }

        /// An I/O failure of either read is no verdict: the load is refused,
        /// and the record and its journal stay where they are, untouched,
        /// with nothing copied.
        #[test]
        fn a_read_error_of_the_record_or_the_journal_refuses_the_load_and_moves_nothing() {
            for rel in ["v1/documents/a.md.json", "v1/documents/a.md.journal"] {
                let (_config, _root, workspace) = fixture();
                let (bytes, _) = journal_over(ID, &TEXTS);
                put(&workspace, Some(&named(Some(ID))), Some(&bytes));
                let record = live(&workspace, "json");
                let (guard, fired) = fail_read(&workspace, rel);
                let refused = load(&workspace, RecoveryKind::Document, "a.md");
                drop(guard);
                assert!(fired.load(Ordering::SeqCst) > 0, "{rel}: the hook fired");
                assert!(refused.is_err(), "{rel}: {refused:?}");
                assert_eq!(live(&workspace, "json"), record, "{rel}");
                assert_eq!(live(&workspace, "journal"), Some(bytes), "{rel}");
                assert!(
                    set_aside_files(sessions(&workspace).root()).is_empty(),
                    "{rel}"
                );
            }
        }

        /// A frame that fails its check before one that verifies: the
        /// frames before it replay, and the journal is preserved before the
        /// replay is used; it stays at its name, and so does the record.
        #[test]
        fn a_failing_frame_before_one_that_verifies_is_preserved_and_replays_up_to_it() {
            let (_config, _root, workspace) = fixture();
            let (mut bytes, starts) = journal_over(ID, &TEXTS);
            bytes[starts[1] + 14] ^= 0x01;
            put(&workspace, Some(&named(Some(ID))), Some(&bytes));
            let record = live(&workspace, "json");
            let load = loaded(&workspace);
            assert_eq!(head_text(&load), Some(TEXTS[0]));
            assert!(load.head.as_ref().is_some_and(|head| head.damaged_after));
            assert!(load.record.is_some());
            assert_eq!(
                set_aside_files(sessions(&workspace).root()),
                vec![("a.md.journal".to_string(), bytes.clone())]
            );
            assert_eq!(live(&workspace, "json"), record);
            assert_eq!(live(&workspace, "journal"), Some(bytes));
        }

        /// The record's own journal whose verified frame breaks a rule of
        /// the replay (a batch off the running version, a payload of an
        /// unknown kind) is content damage: preserved, then removed, and the
        /// record loads alone.
        #[test]
        fn content_damage_is_preserved_then_removed_and_the_record_loads_alone() {
            let mut off = journal::start(ID, 2).unwrap();
            let update = UpdateJson {
                client_id: "a".into(),
                changes: replace_diff("", "x"),
            };
            off.extend(journal::batch_frame(5, &[update], "x").unwrap());
            let mut unknown = journal_over(ID, &TEXTS[..1]).0;
            unknown.extend(
                chan_workspace::journal_frames::frame(br#"{"k":"later","version":3}"#).unwrap(),
            );
            for bytes in [off, unknown] {
                let (_config, _root, workspace) = fixture();
                put(&workspace, Some(&named(Some(ID))), Some(&bytes));
                let record = live(&workspace, "json");
                let load = loaded(&workspace);
                assert!(load.record.is_some() && load.head.is_none());
                assert_eq!(load.aside.len(), 1);
                assert_eq!(
                    set_aside_files(sessions(&workspace).root()),
                    vec![("a.md.journal".to_string(), bytes)]
                );
                assert_eq!(live(&workspace, "json"), record);
                assert_eq!(live(&workspace, "journal"), None);
            }
        }

        /// A journal whose first frame is `header`, then one batch over the
        /// record [`named`] at version 2.
        fn headed(header: &str) -> Vec<u8> {
            let mut bytes = chan_workspace::journal_frames::MAGIC.to_vec();
            bytes.extend(chan_workspace::journal_frames::frame(header.as_bytes()).unwrap());
            let update = UpdateJson {
                client_id: "a".into(),
                changes: replace_diff("", "x"),
            };
            bytes.extend(journal::batch_frame(2, &[update], "x").unwrap());
            bytes
        }

        /// A journal whose first frame verifies, is a `journal` frame and
        /// names the record's id, but whose `base` is invalid, missing or
        /// not the record's version, is the record's, with content damage:
        /// it is preserved, a copy of exactly its bytes told of with a reason
        /// that says what is wrong with its header, then removed, and the
        /// record loads alone.
        #[test]
        fn a_header_of_the_records_id_with_an_invalid_base_is_preserved_and_the_record_loads_alone()
        {
            for (header, says) in [
                (
                    format!(r#"{{"k":"journal","id":"{ID}","base":"bad"}}"#),
                    "header is invalid",
                ),
                (
                    format!(r#"{{"k":"journal","id":"{ID}"}}"#),
                    "header is invalid",
                ),
                (
                    format!(r#"{{"k":"journal","id":"{ID}","base":7}}"#),
                    "based on version 7",
                ),
            ] {
                let bytes = headed(&header);
                let (_config, _root, workspace) = fixture();
                put(&workspace, Some(&named(Some(ID))), Some(&bytes));
                let record = live(&workspace, "json");
                let load = loaded(&workspace);
                assert_eq!(
                    set_aside_files(sessions(&workspace).root()),
                    vec![("a.md.journal".to_string(), bytes)],
                    "{header}: the journal is preserved"
                );
                let reasons: Vec<&str> = load
                    .aside
                    .iter()
                    .map(|aside| aside.reason.as_str())
                    .collect();
                assert!(
                    reasons.len() == 1 && reasons[0].contains(says),
                    "{header}: {reasons:?}"
                );
                assert!(
                    load.record.is_some() && load.head.is_none(),
                    "{header}: the record loads alone"
                );
                assert_eq!(live(&workspace, "json"), record, "{header}");
                assert_eq!(live(&workspace, "journal"), None, "{header}");
            }
        }

        /// A first frame that names another id, beside a record, and one
        /// that names the record's id in a journal alone, each with an
        /// invalid `base`, are void: removed, with nothing copied.
        #[test]
        fn a_header_of_another_id_or_alone_with_an_invalid_base_is_void() {
            for (record, id) in [(Some(named(Some(ID))), OTHER), (None, ID)] {
                let bytes = headed(&format!(r#"{{"k":"journal","id":"{id}","base":"bad"}}"#));
                let (_config, _root, workspace) = fixture();
                put(&workspace, record.as_ref(), Some(&bytes));
                let load = loaded(&workspace);
                assert_eq!(load.record.is_some(), record.is_some(), "{id}");
                assert!(load.head.is_none() && load.aside.is_empty(), "{id}");
                assert_eq!(live(&workspace, "journal"), None, "{id}");
                assert!(
                    set_aside_files(sessions(&workspace).root()).is_empty(),
                    "{id}"
                );
            }
        }

        /// The listing names a path that has a journal and no record, so
        /// the open visits it: after the listing and a visit, a void journal
        /// alone is gone.
        #[test]
        fn a_listed_path_with_a_void_journal_and_no_record_has_no_journal_after_a_visit() {
            let (_config, _root, workspace) = fixture();
            put(&workspace, None, Some(&journal_over(ID, &TEXTS).0));
            for path in list(&workspace, RecoveryKind::Document).unwrap() {
                load(&workspace, RecoveryKind::Document, &path).unwrap();
            }
            assert_eq!(live(&workspace, "journal"), None);
        }

        /// A document whose name begins as the atomic writer's temporaries
        /// do has its record and journal found like any other: the open's
        /// scan names it once, and its load replays the journal.
        #[test]
        fn a_document_named_with_the_writers_prefix_is_found_by_the_scan() {
            let (_config, _root, workspace) = fixture();
            let path = ".chan-write-notes.md";
            let mut record = named(Some(ID));
            record.path = path.to_string();
            let stored = store_reported(&workspace, &record);
            assert!(matches!(stored, Outcome::Done(())), "{stored:?}");
            let made = sessions(&workspace)
                .create_exclusive(&journal_path(path).unwrap(), &journal_over(ID, &TEXTS).0);
            assert!(matches!(made, Outcome::Done(_)), "{made:?}");
            assert_eq!(
                list(&workspace, RecoveryKind::Document).unwrap(),
                vec![path.to_string()],
                "the scan finds the record"
            );
            let load = load(&workspace, RecoveryKind::Document, path).unwrap();
            assert!(load.record.is_some());
            assert_eq!(head_text(&load), Some(TEXTS[2]));
        }

        /// A journal set aside alone is named once by the reset's pre-check:
        /// its path once, its file once, where it is set aside.
        #[test]
        fn a_journal_set_aside_alone_is_named_once() {
            let (_config, _root, workspace) = fixture();
            let (mut bytes, starts) = journal_over(ID, &TEXTS);
            bytes[starts[0] + 14] ^= 0x01;
            put(&workspace, None, Some(&bytes));
            let [copy] = <[UnusableRecord; 1]>::try_from(loaded(&workspace).aside).unwrap();
            assert_eq!(live(&workspace, "journal"), None);
            let found = unsettled(&workspace, RecoveryKind::Document);
            assert_eq!(found.paths, vec!["a.md".to_string()]);
            assert_eq!(
                found
                    .unusable
                    .iter()
                    .map(|entry| entry.record.clone())
                    .collect::<Vec<_>>(),
                vec![copy.record]
            );
        }

        /// The reset's pre-check names a journal alone that is not void, at
        /// its name, and not a void one; the forget's settle step removes a
        /// void journal alone, keeps a copy of the journal of a clean
        /// record's own id before it sweeps the pair, record first, and
        /// leaves a damaged journal of another id.
        #[test]
        fn the_pre_check_names_and_the_settle_step_removes_journals_by_what_they_are() {
            let (_config, _root, workspace) = fixture();
            put(&workspace, None, Some(&journal_over(ID, &TEXTS).0));
            assert!(unsettled(&workspace, RecoveryKind::Document).is_empty());
            settle_recovery_records(sessions(&workspace));
            assert_eq!(live(&workspace, "journal"), None);

            let (mut damaged, starts) = journal_over(ID, &TEXTS);
            damaged[starts[0] + 14] ^= 0x01;
            put(&workspace, None, Some(&damaged));
            let found = unsettled(&workspace, RecoveryKind::Document);
            assert_eq!(found.paths, vec!["a.md".to_string()]);
            settle_recovery_records(sessions(&workspace));
            assert_eq!(live(&workspace, "journal"), Some(damaged.clone()));
            sessions(&workspace)
                .remove("v1/documents/a.md.journal")
                .unwrap();

            let mut clean = named(Some(ID));
            clean.lifecycle = RecoveryState::Clean;
            let own = journal_over(ID, &TEXTS).0;
            put(&workspace, Some(&clean), Some(&own));
            settle_recovery_records(sessions(&workspace));
            assert_eq!(
                (live(&workspace, "json"), live(&workspace, "journal")),
                (None, None)
            );
            assert_eq!(
                set_aside_files(sessions(&workspace).root()),
                vec![("a.md.journal".to_string(), own)]
            );

            let (mut stray, starts) = journal_over(OTHER, &TEXTS);
            stray[starts[0] + 14] ^= 0x01;
            put(&workspace, Some(&clean), Some(&stray));
            let found = unsettled(&workspace, RecoveryKind::Document);
            assert_eq!(found.paths, vec!["a.md".to_string()]);
            settle_recovery_records(sessions(&workspace));
            assert_eq!(
                (live(&workspace, "json"), live(&workspace, "journal")),
                (None, Some(stray))
            );
        }

        /// A link, a directory or a FIFO at the record's or the journal's
        /// name cannot be read or copied: the load is refused, and it and
        /// the other file are left where they are, with nothing copied.
        #[test]
        fn a_name_that_is_not_a_regular_file_refuses_the_load_and_is_left() {
            #[cfg(unix)]
            let kinds = ["directory", "symlink", "fifo"];
            #[cfg(not(unix))]
            let kinds = ["directory"];
            for file in ["json", "journal"] {
                for kind in kinds {
                    let (_config, _root, workspace) = fixture();
                    let (bytes, _) = journal_over(ID, &TEXTS);
                    match file {
                        "json" => put(&workspace, None, Some(&bytes)),
                        _ => put(&workspace, Some(&named(Some(ID))), None),
                    }
                    let other = live(&workspace, if file == "json" { "journal" } else { "json" });
                    let root = sessions(&workspace).root().to_path_buf();
                    let at = root.join(format!("v1/documents/a.md.{file}"));
                    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                    match kind {
                        "directory" => std::fs::create_dir(&at).unwrap(),
                        #[cfg(unix)]
                        "symlink" => {
                            std::os::unix::fs::symlink(root.join("elsewhere"), &at).unwrap()
                        }
                        _ => {
                            let made = std::process::Command::new("mkfifo")
                                .arg(&at)
                                .status()
                                .unwrap();
                            assert!(made.success());
                        }
                    }
                    let refused = load(&workspace, RecoveryKind::Document, "a.md");
                    assert!(refused.is_err(), "{file} {kind}: {refused:?}");
                    let left = std::fs::symlink_metadata(&at).unwrap();
                    assert!(!left.is_file(), "{file} {kind}: left");
                    let other_now =
                        live(&workspace, if file == "json" { "journal" } else { "json" });
                    assert_eq!(other_now, other, "{file} {kind}: the other file stays");
                    assert!(set_aside_files(&root).is_empty(), "{file} {kind}");
                }
            }
        }
    }

    mod aside {
        use super::super::*;
        use super::pair::{journal_over, live, named, put, sessions, set_aside_files, ID, TEXTS};
        use super::{fixture, write_raw};
        use chan_workspace::sidecar_store::stages::{self, Stage};
        use std::path::Path;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// Copy the tree at `from` to `to`, a plain recursive copy: what a
        /// kill at this instant leaves for a restart to read.
        fn copy_tree(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                let target = to.join(entry.file_name());
                if kind.is_dir() {
                    copy_tree(&entry.path(), &target);
                } else if kind.is_file() {
                    std::fs::copy(entry.path(), &target).unwrap();
                }
            }
        }

        /// Act on the `nth` reach of `stage` named `rel` in `root`'s store
        /// with `act`, which answers the stage; every other reach succeeds.
        fn at_stage(
            root: &Path,
            stage: Stage,
            rel: &'static str,
            nth: usize,
            act: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
        ) -> stages::Observing {
            let root = root.to_path_buf();
            let seen = AtomicUsize::new(0);
            stages::observe(move |at, named, reached| {
                if at == root.as_path()
                    && named == rel
                    && reached == stage
                    && seen.fetch_add(1, Ordering::SeqCst) + 1 == nth
                {
                    return act();
                }
                Ok(())
            })
        }

        #[test]
        fn stabilization_proves_a_missing_selector_and_clears_orphan_cache() {
            let (_config, _root, workspace) = fixture();
            let store = sessions(&workspace);
            let key = lineage::Key::new("a.md").unwrap();
            store
                .publish_record(&key.tail, AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"orphan")
                })
                .into_result()
                .unwrap();
            let fault = at_stage(
                store.root(),
                Stage::UnlinkDirSync,
                "lineage/f/a.md",
                2,
                || Err(std::io::Error::other("cannot prove absence")),
            );
            assert!(stabilize_load(&workspace, "a.md").is_err());
            drop(fault);
            assert!(stabilize_load(&workspace, "a.md").is_ok());
            assert_eq!(store.read_strict(&key.tail, 0).unwrap(), StrictRead::Absent);
            assert!(matches!(key.read(store), Ok(lineage::Metadata::Missing)));
            assert!(pair_absent(store, "a.md").unwrap());
        }

        #[test]
        fn stabilization_leaves_corrupt_files_for_preservation() {
            let (_config, _root, workspace) = fixture();
            let store = sessions(&workspace);
            let key = lineage::Key::new("a.md").unwrap();
            store
                .publish_record(&key.record, AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"{")
                })
                .into_result()
                .unwrap();
            assert!(stabilize_load(&workspace, "a.md").is_ok());
            assert!(matches!(key.read(store), Ok(lineage::Metadata::Damaged)));
            write_raw(&workspace, b"{");
            assert!(stabilize_load(&workspace, "a.md").is_ok());
            assert_eq!(live(&workspace, "json"), Some(b"{".to_vec()));
            assert!(
                load(&workspace, RecoveryKind::Document, "a.md")
                    .unwrap()
                    .discarded
            );
            assert_eq!(store.list("lineage/bad").unwrap().records.len(), 1);
            assert_eq!(set_aside_files(store.root()).len(), 1);
        }

        #[test]
        fn unproved_selector_retirement_retries_cleanup_instead_of_repairing_a_missing_pair() {
            let (_config, _root, workspace) = fixture();
            let store = sessions(&workspace);
            let key = lineage::Key::new("a.md").unwrap();
            put(&workspace, Some(&named(Some(ID))), None);
            let mut image = lineage::Image::new(2, None);
            image.owner = Some(ID.to_string());
            key.publish(store, None, Some(&image))
                .into_result()
                .unwrap();
            store
                .replace_cache(&key.tail, b"tail")
                .into_result()
                .unwrap();
            let index = lineage::index::Index::default();
            index.inventory(&workspace).unwrap();
            let fault = at_stage(
                store.root(),
                Stage::UnlinkDirSync,
                "lineage/f/a.md",
                2,
                || Err(std::io::Error::other("cannot prove selector removal")),
            );
            let result = lineage::History::retire_with(
                &workspace,
                &index,
                "a.md",
                || remove_pair(&workspace, "a.md"),
                |_| {
                    index.protect("a.md", true);
                    Outcome::Done(())
                },
            );
            drop(fault);
            result.into_result().unwrap();
            assert!(matches!(key.read(store), Ok(lineage::Metadata::Missing)));
            assert!(index.retiring("a.md"));
            assert!(!index.unsettled("a.md"));
            #[cfg(unix)]
            assert_eq!(index.charged_tail_bytes("a.md"), 0);
            index.retire(store, "a.md").unwrap();
            assert!(!index.persisted("a.md"));
        }

        #[test]
        fn unsettled_reuses_verified_copies_when_set_aside_is_retried() {
            let (_config, _root, workspace) = fixture();
            let store = sessions(&workspace);
            write_raw(&workspace, b"{");
            let fault = at_stage(
                store.root(),
                Stage::Unlink,
                "v1/documents/a.md.json",
                1,
                || Err(std::io::Error::other("cannot remove unusable record")),
            );
            assert_eq!(
                unsettled(&workspace, RecoveryKind::Document).paths,
                ["a.md"]
            );
            drop(fault);
            assert_eq!(live(&workspace, "json"), Some(b"{".to_vec()));
            assert_eq!(set_aside_files(store.root()).len(), 1);
            assert_eq!(
                unsettled(&workspace, RecoveryKind::Document).paths,
                ["a.md"]
            );
            assert!(live(&workspace, "json").is_none());
            assert_eq!(set_aside_files(store.root()).len(), 1);
        }

        #[test]
        fn unsettled_removes_cache_before_retiring_the_fenced_selector() {
            let (_config, _root, workspace) = fixture();
            let store = sessions(&workspace);
            let key = lineage::Key::new("a.md").unwrap();
            write_raw(&workspace, b"{");
            let image = lineage::Image::new(0, Some(lineage::Checkpoint::new(Some(0), None, b"a")));
            key.publish(store, None, Some(&image))
                .into_result()
                .unwrap();
            store
                .replace_cache(&key.tail, b"stale")
                .into_result()
                .unwrap();
            let fault = at_stage(
                store.root(),
                Stage::Unlink,
                "lineage/f/a.md/tail",
                1,
                || Err(std::io::Error::other("cannot remove tail")),
            );
            assert_eq!(
                unsettled(&workspace, RecoveryKind::Document).paths,
                ["a.md"]
            );
            drop(fault);
            assert!(matches!(key.read(store), Ok(lineage::Metadata::Images(_))));
            assert_eq!(live(&workspace, "json"), Some(b"{".to_vec()));
            assert_eq!(
                unsettled(&workspace, RecoveryKind::Document).paths,
                ["a.md"]
            );
            assert!(live(&workspace, "json").is_none());
            assert!(matches!(key.read(store), Ok(lineage::Metadata::Missing)));
            assert_eq!(store.read_strict(&key.tail, 0).unwrap(), StrictRead::Absent);
        }

        /// The cuts of a set-aside of an unusable record and its journal,
        /// each a stage reached and how many times: (a) before the
        /// journal's copy; (b) inside it, a short file under `unusable/`;
        /// (c) after its sync and before its read-back; (d) after its
        /// read-back; (e) after the record's copy; (f) after the record's
        /// removal; (g) after the journal's.
        /// A cut's label, and the stage it is at, named by its path, with
        /// how many times it is reached first; none for after the end.
        type Cut = (&'static str, Option<(Stage, &'static str, usize)>);

        const CUTS: [Cut; 7] = [
            (
                "a",
                Some((Stage::CopyCreate, "unusable/documents/a.md.journal", 1)),
            ),
            (
                "b",
                Some((Stage::CopyWrite, "unusable/documents/a.md.journal", 2)),
            ),
            (
                "c",
                Some((Stage::CopyReadBack, "unusable/documents/a.md.journal", 1)),
            ),
            (
                "d",
                Some((Stage::CopyCreate, "unusable/documents/a.md.json", 1)),
            ),
            ("e", Some((Stage::Unlink, "v1/documents/a.md.json", 1))),
            ("f", Some((Stage::Unlink, "v1/documents/a.md.journal", 1))),
            ("g", None),
        ];

        /// A kill at any point of setting aside an unusable record with its
        /// journal leaves the record at its name until both copies are
        /// `Done`, and the journal until the record's removal is; the
        /// pre-check at the cut names the document once, and a restart over
        /// what the kill left, with a fresh store, copies again where it
        /// must, so `unusable/` holds a whole copy of each file.
        #[test]
        fn a_set_aside_killed_at_any_point_keeps_the_pair_until_both_copies_are_done() {
            let record = b"{not json".to_vec();
            // Longer than one chunk of a copy, so a cut inside it leaves a
            // short file.
            let (journal, _) = journal_over(ID, &["x".repeat(100_000).as_str()]);
            for (at, (label, cut)) in CUTS.into_iter().enumerate() {
                let (_config, _root, workspace) = fixture();
                write_raw(&workspace, &record);
                put(&workspace, None, Some(&journal));
                let root = sessions(&workspace).root().to_path_buf();
                let kill = tempfile::tempdir().unwrap();
                let left = kill.path().join("store");
                let taken = Arc::new(AtomicUsize::new(0));
                let guard = cut.map(|(stage, rel, nth)| {
                    let (from, left, taken) = (root.clone(), left.clone(), Arc::clone(&taken));
                    at_stage(&root, stage, rel, nth, move || {
                        copy_tree(&from, &left);
                        taken.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                });
                let loaded = load(&workspace, RecoveryKind::Document, "a.md");
                drop(guard);
                if cut.is_none() {
                    copy_tree(&root, &left);
                    taken.fetch_add(1, Ordering::SeqCst);
                }
                assert_eq!(
                    taken.load(Ordering::SeqCst),
                    1,
                    "{label}: the cut was reached"
                );
                assert!(loaded.is_ok_and(|load| load.record.is_none()), "{label}");

                let at_name =
                    |file: &str| std::fs::read(left.join(format!("v1/documents/a.md.{file}"))).ok();
                assert_eq!(
                    at_name("json"),
                    (at < 5).then(|| record.clone()),
                    "{label}: the record is at its name until both copies are Done"
                );
                assert_eq!(
                    at_name("journal"),
                    (at < 6).then(|| journal.clone()),
                    "{label}: the journal is at its name until the record's removal is Done"
                );

                let scanned = kill.path().join("scanned");
                copy_tree(&left, &scanned);
                let store = SidecarStore::open_existing(scanned).unwrap().unwrap();
                assert_eq!(
                    unsettled_in(&store, RecoveryKind::Document, || Ok(&store)).paths,
                    vec!["a.md".to_string()],
                    "{label}: the pre-check names the document once"
                );

                let store = SidecarStore::open_existing(left.clone()).unwrap().unwrap();
                let again = load_document_in(&store, "a.md", || Ok(&store)).unwrap();
                assert!(again.record.is_none(), "{label}");
                assert_eq!(
                    (at_name("json"), at_name("journal")),
                    (None, None),
                    "{label}"
                );
                let kept = set_aside_files(&left);
                for (file, bytes) in [("record", &record), ("journal", &journal)] {
                    assert!(
                        kept.iter().any(|(_, kept)| kept == bytes),
                        "{label}: unusable/ holds a whole copy of the {file}: {:?}",
                        kept.iter()
                            .map(|(name, kept)| (name, kept.len()))
                            .collect::<Vec<_>>()
                    );
                }
            }
        }

        #[test]
        fn cold_retirement_sweeps_void_journals_and_markers_but_keeps_live_pairs() {
            use crate::path_gate::doc_sessions::{empty_record, load_pair, Loaded, Loader};

            for record in [Some(named(Some(ID))), Some(empty_record("a.md")), None] {
                let (_config, _root, workspace) = fixture();
                let store = sessions(&workspace);
                let (journal, _) = journal_over(ID, &TEXTS);
                put(&workspace, record.as_ref(), Some(&journal));
                let before = live(&workspace, "json");
                let index = lineage::index::Index::default();
                index.inventory(&workspace).unwrap();
                index.retirement_owed("a.md");
                let notices = Mutex::new(Vec::new());
                let answer = load_pair(
                    &workspace,
                    "a.md",
                    Loader::Attach,
                    &notices,
                    &index,
                    &mut None,
                );
                if record.as_ref().is_some_and(|r| !settled(r)) {
                    assert!(matches!(answer, Loaded::Refused(_)));
                    assert_eq!(live(&workspace, "json"), before);
                    assert_eq!(live(&workspace, "journal"), Some(journal));
                    assert!(index.retiring("a.md"));
                } else {
                    assert!(matches!(answer, Loaded::NoPair { .. }));
                    assert!(pair_absent(store, "a.md").unwrap());
                    assert!(!index.persisted("a.md"));
                }
            }
        }

        /// A copy whose read-back fails is not `Done`: its source stays at
        /// its name, and the load is refused.
        #[test]
        fn a_set_aside_whose_read_back_fails_leaves_its_source_and_refuses_the_load() {
            for rel in [
                "unusable/documents/a.md.journal",
                "unusable/documents/a.md.json",
            ] {
                let (_config, _root, workspace) = fixture();
                let (journal, _) = journal_over(ID, &TEXTS);
                write_raw(&workspace, b"{not json");
                put(&workspace, None, Some(&journal));
                let root = sessions(&workspace).root().to_path_buf();
                let fired = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&fired);
                let guard = at_stage(&root, Stage::CopyReadBack, rel, 1, move || {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err(std::io::Error::other("injected read-back failure"))
                });
                let refused = load(&workspace, RecoveryKind::Document, "a.md");
                drop(guard);
                assert_eq!(fired.load(Ordering::SeqCst), 1, "{rel}: the hook fired");
                assert!(refused.is_err(), "{rel}: {refused:?}");
                assert_eq!(
                    live(&workspace, "json"),
                    Some(b"{not json".to_vec()),
                    "{rel}"
                );
                assert_eq!(live(&workspace, "journal"), Some(journal), "{rel}");
            }
        }

        /// Fail the create of `rel`, a copy's first name, in `workspace`'s
        /// store, counting the failures.
        pub(super) fn fail_copy(
            workspace: &Workspace,
            rel: &'static str,
        ) -> (stages::Observing, Arc<AtomicUsize>) {
            let fired = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&fired);
            let guard = at_stage(
                sessions(workspace).root(),
                Stage::CopyCreate,
                rel,
                1,
                move || {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Err(std::io::Error::other("injected copy failure"))
                },
            );
            (guard, fired)
        }

        /// Content damage whose copy is not `Done` refuses the load: nothing
        /// is built or removed, and the journal stays at its name.
        #[test]
        fn content_damage_whose_copy_fails_refuses_the_load_and_removes_nothing() {
            let (_config, _root, workspace) = fixture();
            let mut bytes = journal_over(ID, &TEXTS[..1]).0;
            bytes.extend(
                chan_workspace::journal_frames::frame(br#"{"k":"later","version":3}"#).unwrap(),
            );
            put(&workspace, Some(&named(Some(ID))), Some(&bytes));
            let record = live(&workspace, "json");
            let (guard, fired) = fail_copy(&workspace, "unusable/documents/a.md.journal");
            let refused = load(&workspace, RecoveryKind::Document, "a.md");
            drop(guard);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(live(&workspace, "json"), record);
            assert_eq!(live(&workspace, "journal"), Some(bytes));
            assert!(set_aside_files(sessions(&workspace).root()).is_empty());
        }

        /// A journal whose framing is damaged, alone or beside a record of
        /// another id, is preserved and then removed; with its copy made to
        /// fail it stays at its name and the load is refused.
        #[test]
        fn a_damaged_journal_alone_or_of_another_id_is_preserved_then_removed_or_refuses() {
            for record in [None, Some(named(Some(ID)))] {
                let (mut bytes, starts) = journal_over("fedcba9876543210fedcba9876543210", &TEXTS);
                bytes[starts[1] + 14] ^= 0x01;
                let beside = if record.is_some() { "beside" } else { "alone" };

                let (_config, _root, workspace) = fixture();
                put(&workspace, record.as_ref(), Some(&bytes));
                let (guard, fired) = fail_copy(&workspace, "unusable/documents/a.md.journal");
                let refused = load(&workspace, RecoveryKind::Document, "a.md");
                drop(guard);
                assert_eq!(fired.load(Ordering::SeqCst), 1, "{beside}: the hook fired");
                assert!(refused.is_err(), "{beside}: {refused:?}");
                assert_eq!(live(&workspace, "journal"), Some(bytes.clone()), "{beside}");
                assert!(
                    set_aside_files(sessions(&workspace).root()).is_empty(),
                    "{beside}"
                );

                let load = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
                assert_eq!(load.record.is_some(), record.is_some(), "{beside}");
                assert_eq!(load.aside.len(), 1, "{beside}");
                assert_eq!(
                    set_aside_files(sessions(&workspace).root()),
                    vec![("a.md.journal".to_string(), bytes)],
                    "{beside}"
                );
                assert_eq!(live(&workspace, "journal"), None, "{beside}");
            }
        }

        /// Remove the empty directory `unusable/documents` of `workspace`'s
        /// store as a copy is about to create `rel` in it, so that create
        /// finds its directory gone and its source is still there; counting
        /// the removals that took.
        #[cfg(unix)]
        fn lose_directory_at_create(
            workspace: &Workspace,
            rel: &'static str,
        ) -> (stages::Observing, Arc<AtomicUsize>) {
            let root = sessions(workspace).root().to_path_buf();
            let dir = root.join("unusable/documents");
            let removed = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&removed);
            let guard = at_stage(&root, Stage::CopyCreate, rel, 1, move || {
                if std::fs::remove_dir(&dir).is_ok() {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            });
            (guard, removed)
        }

        /// A damaged journal beside a usable record whose copy finds its
        /// directory gone at its create is not preserved, and its source is
        /// not absent: the load is refused, the record and the journal stay
        /// at their names, and nothing is set aside. The next load preserves
        /// the journal and goes on.
        #[cfg(unix)]
        #[test]
        fn a_journal_whose_copy_loses_its_directory_refuses_the_load_and_stays() {
            let (_config, _root, workspace) = fixture();
            let (mut bytes, starts) = journal_over("fedcba9876543210fedcba9876543210", &TEXTS);
            bytes[starts[1] + 14] ^= 0x01;
            put(&workspace, Some(&named(Some(ID))), Some(&bytes));
            let record = live(&workspace, "json");
            let (guard, removed) =
                lose_directory_at_create(&workspace, "unusable/documents/a.md.journal");
            let refused = load(&workspace, RecoveryKind::Document, "a.md");
            drop(guard);
            assert_eq!(removed.load(Ordering::SeqCst), 1, "the directory went");
            assert!(refused.is_err(), "the load is refused: {refused:?}");
            assert_eq!(live(&workspace, "json"), record, "the record stays");
            assert_eq!(
                live(&workspace, "journal"),
                Some(bytes.clone()),
                "the journal stays"
            );
            assert!(set_aside_files(sessions(&workspace).root()).is_empty());

            let load = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
            assert!(load.record.is_some());
            assert_eq!(load.aside.len(), 1);
            assert_eq!(
                set_aside_files(sessions(&workspace).root()),
                vec![("a.md.journal".to_string(), bytes)]
            );
            assert_eq!(live(&workspace, "json"), record);
            assert_eq!(live(&workspace, "journal"), None);
        }

        /// A record this reader cannot use, whose set-aside finds a copy's
        /// directory gone at its create (the journal's, with the journal at
        /// its name, or the record's, with no journal), is not set aside,
        /// and no source is absent: the load is refused, the record and its
        /// journal stay at their names, and nothing is set aside. The next
        /// load sets aside what is there; a journal that is not there needs
        /// no copy.
        #[cfg(unix)]
        #[test]
        fn an_unusable_record_whose_copy_loses_its_directory_refuses_the_load_and_stays() {
            let record = b"{not json".to_vec();
            let (journal, _) = journal_over(ID, &TEXTS);
            for (with_journal, copy) in [
                (true, "unusable/documents/a.md.journal"),
                (false, "unusable/documents/a.md.json"),
            ] {
                let (_config, _root, workspace) = fixture();
                write_raw(&workspace, &record);
                if with_journal {
                    put(&workspace, None, Some(&journal));
                }
                let (guard, removed) = lose_directory_at_create(&workspace, copy);
                let refused = load(&workspace, RecoveryKind::Document, "a.md");
                drop(guard);
                assert_eq!(
                    removed.load(Ordering::SeqCst),
                    1,
                    "{copy}: the directory went"
                );
                assert!(refused.is_err(), "{copy}: the load is refused: {refused:?}");
                assert_eq!(
                    live(&workspace, "json"),
                    Some(record.clone()),
                    "{copy}: the record stays"
                );
                assert_eq!(
                    live(&workspace, "journal"),
                    with_journal.then(|| journal.clone()),
                    "{copy}: the journal stays"
                );
                let root = sessions(&workspace).root().to_path_buf();
                assert!(set_aside_files(&root).is_empty(), "{copy}");

                let load = load(&workspace, RecoveryKind::Document, "a.md").unwrap();
                assert!(load.record.is_none(), "{copy}");
                let mut kept = vec![("a.md.json".to_string(), record.clone())];
                if with_journal {
                    kept.push(("a.md.journal".to_string(), journal.clone()));
                }
                kept.sort();
                assert_eq!(set_aside_files(&root), kept, "{copy}");
                assert_eq!(
                    (live(&workspace, "json"), live(&workspace, "journal")),
                    (None, None),
                    "{copy}"
                );
            }
        }

        /// A document's record and journal set aside twice, its journal's
        /// leaf at the file system's name limit: the journal's second copy
        /// takes the numbered documents directory and the record's `~2`.
        /// The server's listing names each copy under the document once,
        /// and the store's guard holds each back and names the document
        /// once.
        #[test]
        fn a_documents_copies_in_a_numbered_documents_directory_are_listed_under_it_once_each() {
            let (_config, _root, workspace) = fixture();
            let path = format!("{}.md", "n".repeat(244));
            let (record, journal) = (
                recovery_path(RecoveryKind::Document, &path).unwrap(),
                journal_path(&path).unwrap(),
            );
            assert_eq!(journal.rsplit('/').next().map(str::len), Some(255));
            let store = sessions(&workspace);
            for round in ["first", "second"] {
                store
                    .write_atomic_stream(&record, AtomicWriteKind::Bytes, |sink| {
                        sink.write_chunk(format!("{{not json {round}").as_bytes())
                    })
                    .unwrap();
                let made = store.create_exclusive(&journal, round.as_bytes());
                assert!(matches!(made, Outcome::Done(_)), "{round}: {made:?}");
                let aside = set_aside(&workspace, RecoveryKind::Document, &path, "parse");
                assert!(
                    matches!(&aside, Ok(copies) if copies.len() == 2),
                    "{round}: both files are set aside: {aside:?}"
                );
            }
            let root = store.root();
            let copies: Vec<(String, PathBuf)> = [
                format!("unusable/documents/{path}.journal"),
                format!("unusable/documents/{path}.json"),
                format!("unusable/documents/{path}.json~2"),
                format!("unusable/documents~2/{path}.journal"),
            ]
            .into_iter()
            .map(|copy| (path.clone(), root.join(copy)))
            .collect();

            let listed: Vec<(String, PathBuf)> = unusable(&workspace, RecoveryKind::Document)
                .into_iter()
                .map(|aside| (aside.path, aside.record))
                .collect();
            assert_eq!(listed, copies, "each copy is listed under its document");
            let found = unsettled(&workspace, RecoveryKind::Document);
            assert_eq!(found.paths, vec![path.clone()]);
            assert_eq!(found.unusable.len(), copies.len());

            let refused = chan_workspace::sidecar_store::refuse_over_unsaved_text(root, None);
            let Err(ChanError::UnsavedRecoveryText {
                records,
                unreadable,
                ..
            }) = &refused
            else {
                panic!("the guard refuses the wipe: {refused:?}");
            };
            assert_eq!(
                records.len(),
                copies.len(),
                "the guard holds every copy back: {records:?}"
            );
            assert_eq!(held_paths(records, unreadable), vec![path]);
        }
    }

    mod settled_pair {
        use super::super::*;
        use super::aside::fail_copy;
        use super::pair::{journal_over, live, named, put, sessions, set_aside_files, ID, TEXTS};
        use super::{fixture, strings};
        use chan_workspace::{Library, ResetMode, UnsavedText};
        use std::path::Path;
        use std::sync::atomic::Ordering;

        /// The journals of the record's own id a record that holds nothing
        /// unwritten may have beside it, by what each is: one that replays,
        /// one with content damage, and one whose framing is damaged after
        /// the frames it replays.
        fn own_journals() -> [(&'static str, Vec<u8>); 3] {
            let replays = journal_over(ID, &TEXTS).0;
            let mut content = journal_over(ID, &TEXTS[..1]).0;
            content.extend(
                chan_workspace::journal_frames::frame(br#"{"k":"later","version":3}"#).unwrap(),
            );
            let (mut damaged, starts) = journal_over(ID, &TEXTS);
            damaged[starts[1] + 14] ^= 0x01;
            [
                ("replays", replays),
                ("content damage", content),
                ("damaged after", damaged),
            ]
        }

        /// The record [`named`] names the journal [`ID`] in, in `lifecycle`.
        fn settled(lifecycle: RecoveryState) -> RecoveryRecord {
            let mut record = named(Some(ID));
            record.lifecycle = lifecycle;
            record
        }

        /// What is at the name of `a.md`'s `file` in the store at `root`.
        fn at_name(root: &Path, file: &str) -> Option<Vec<u8>> {
            std::fs::read(root.join(format!("v1/documents/a.md.{file}"))).ok()
        }

        /// The files a guard's refusal names, and the paths it names them
        /// by, each once.
        fn held(refused: &Result<impl std::fmt::Debug, ChanError>) -> (Vec<String>, Vec<String>) {
            let Err(ChanError::UnsavedRecoveryText {
                records,
                unreadable,
                ..
            }) = refused
            else {
                panic!("the guard does not hold the wipe back: {refused:?}");
            };
            (records.clone(), held_paths(records, unreadable))
        }

        /// A record that holds nothing unwritten, clean or removed, beside a
        /// journal of its own id, which no writer leaves there, is held by
        /// the check a forget and a reset run first: the document is named
        /// once, and the journal where it is, whether it replays, holds
        /// content damage, or has its framing damaged after the frames it
        /// replays. Nothing is moved.
        #[test]
        fn the_pre_check_holds_a_settled_records_own_journal() {
            for lifecycle in [RecoveryState::Clean, RecoveryState::Removed] {
                for (kind, bytes) in own_journals() {
                    let label = format!("{lifecycle:?}, {kind}");
                    let (_config, _root, workspace) = fixture();
                    put(&workspace, Some(&settled(lifecycle.clone())), Some(&bytes));
                    let record = live(&workspace, "json");
                    let found = unsettled(&workspace, RecoveryKind::Document);
                    assert_eq!(
                        found.paths,
                        strings(&["a.md"]),
                        "{label}: the document is held"
                    );
                    assert_eq!(
                        found
                            .unusable
                            .iter()
                            .map(|entry| entry.record.clone())
                            .collect::<Vec<_>>(),
                        vec![sessions(&workspace)
                            .root()
                            .join("v1/documents/a.md.journal")],
                        "{label}: the journal is named where it is"
                    );
                    assert_eq!(live(&workspace, "json"), record, "{label}");
                    assert_eq!(live(&workspace, "journal"), Some(bytes), "{label}");
                    assert!(
                        set_aside_files(sessions(&workspace).root()).is_empty(),
                        "{label}"
                    );
                }
            }
        }

        /// The settle step a forget runs keeps a verified copy of a settled
        /// record's own journal under `unusable/` before it sweeps the pair,
        /// and only then removes the record and the journal, so the journal
        /// is never left alone at its name, where it would read as void. The
        /// copy then holds a wipe back, named by its document.
        #[test]
        fn the_settle_step_keeps_a_settled_records_own_journal_before_it_sweeps_the_pair() {
            for lifecycle in [RecoveryState::Clean, RecoveryState::Removed] {
                for (kind, bytes) in own_journals() {
                    let label = format!("{lifecycle:?}, {kind}");
                    let (_config, _root, workspace) = fixture();
                    put(&workspace, Some(&settled(lifecycle.clone())), Some(&bytes));
                    let root = sessions(&workspace).root().to_path_buf();
                    settle_recovery_records(sessions(&workspace));
                    assert_eq!(
                        set_aside_files(&root),
                        vec![("a.md.journal".to_string(), bytes)],
                        "{label}: a copy of exactly the journal is kept"
                    );
                    assert_eq!(
                        (at_name(&root, "json"), at_name(&root, "journal")),
                        (None, None),
                        "{label}: the pair is swept"
                    );
                    let refused =
                        chan_workspace::sidecar_store::refuse_over_unsaved_text(&root, None);
                    assert_eq!(
                        held(&refused),
                        (
                            strings(&["unusable/documents/a.md.journal"]),
                            strings(&["a.md"])
                        ),
                        "{label}"
                    );
                }
            }
        }

        /// A settled record's own journal whose copy fails at the store's
        /// create leaves the whole pair at its names, and the forget that
        /// settled it is refused, naming the document once.
        #[test]
        fn a_settled_records_own_journal_whose_copy_fails_stays_whole_and_holds_the_forget() {
            for (kind, bytes) in own_journals() {
                let (config, root, workspace) = fixture();
                put(
                    &workspace,
                    Some(&settled(RecoveryState::Clean)),
                    Some(&bytes),
                );
                let record = live(&workspace, "json");
                let store = sessions(&workspace).root().to_path_buf();
                let (guard, fired) = fail_copy(&workspace, "unusable/documents/a.md.journal");
                drop(workspace);
                let library = Library::open_at(config.path().join("config.toml")).unwrap();
                let refused = library.unregister_workspace(
                    root.path(),
                    UnsavedText::Refuse,
                    &settle_recovery_records,
                );
                drop(guard);
                assert_eq!(
                    (at_name(&store, "json"), at_name(&store, "journal")),
                    (record, Some(bytes)),
                    "{kind}: the pair stays whole"
                );
                assert!(set_aside_files(&store).is_empty(), "{kind}");
                assert_eq!(fired.load(Ordering::SeqCst), 1, "{kind}: the hook fired");
                assert_eq!(
                    held(&refused),
                    (
                        strings(&["v1/documents/a.md.journal", "v1/documents/a.md.json"]),
                        strings(&["a.md"])
                    ),
                    "{kind}: the forget is refused"
                );
                assert_eq!(library.list_workspaces().len(), 1, "{kind}");
            }
        }

        /// A forget of a workspace no server holds, whose store holds a
        /// settled record beside a journal of its own id, keeps a copy of the
        /// journal before its settle step sweeps the pair, and is refused
        /// over that copy, naming the document once.
        #[test]
        fn an_unmounted_forget_keeps_a_settled_records_own_journal_and_is_refused() {
            for (kind, bytes) in own_journals() {
                let (config, root, workspace) = fixture();
                put(
                    &workspace,
                    Some(&settled(RecoveryState::Clean)),
                    Some(&bytes),
                );
                let store = sessions(&workspace).root().to_path_buf();
                drop(workspace);
                let library = Library::open_at(config.path().join("config.toml")).unwrap();
                let refused = library.unregister_workspace(
                    root.path(),
                    UnsavedText::Refuse,
                    &settle_recovery_records,
                );
                assert_eq!(
                    set_aside_files(&store),
                    vec![("a.md.journal".to_string(), bytes)],
                    "{kind}: the forget keeps the journal"
                );
                assert_eq!(
                    held(&refused),
                    (
                        strings(&["unusable/documents/a.md.journal"]),
                        strings(&["a.md"])
                    ),
                    "{kind}: the forget is refused"
                );
                assert_eq!(library.list_workspaces().len(), 1, "{kind}");
            }
        }

        #[tokio::test]
        async fn clean_lineage_survives_state_reset_and_is_wiped_by_everything_and_forget() {
            use crate::path_gate::doc_sessions::changes::{replace_diff, UpdateJson};
            use crate::path_gate::doc_sessions::DocRegistry;
            use crate::self_writes::SelfWrites;
            use std::sync::Arc;

            for forget in [false, true] {
                let (config, root, workspace) = fixture();
                workspace.put_session("win-1", b"layout").unwrap();
                workspace.write_text("a.md", "base").unwrap();
                let registry = Arc::new(DocRegistry::new());
                let page = registry
                    .attach(&workspace, "a.md", "win-1", None)
                    .await
                    .unwrap();
                let update = UpdateJson {
                    client_id: "c1".into(),
                    changes: replace_diff("base", "saved"),
                };
                page.push(Ok(&workspace), 0, None, vec![update])
                    .await
                    .unwrap();
                let unwritten = registry.flush_all(&workspace, &SelfWrites::new()).await;
                assert!(unwritten.is_empty(), "{unwritten:?}");
                drop(page);
                drop(registry);

                let store = sessions(&workspace);
                let key = lineage::Key::new("a.md").unwrap();
                let image = key
                    .read(store)
                    .unwrap()
                    .select(lineage::Selector::Clean)
                    .unwrap();
                assert_eq!(key.load_tail(store, &image, "saved").entries.len(), 1);
                assert!(unsettled(&workspace, RecoveryKind::Document).is_empty());
                let store = store.root().to_path_buf();
                let bytes =
                    || [&key.record, &key.tail].map(|rel| std::fs::read(store.join(rel)).unwrap());
                let before = bytes();
                drop(workspace);

                let library = Library::open_at(config.path().join("config.toml")).unwrap();
                let reset = library
                    .reset_workspace(root.path(), ResetMode::State)
                    .unwrap();
                assert!(reset.removed_entries > 0, "the State reset did no work");
                assert_eq!(bytes(), before);
                chan_workspace::sidecar_store::refuse_over_unsaved_text(&store, None).unwrap();
                if forget {
                    let removed = library.unregister_workspace(
                        root.path(),
                        UnsavedText::Refuse,
                        &settle_recovery_records,
                    );
                    assert!(removed.unwrap());
                } else {
                    library
                        .reset_workspace(root.path(), ResetMode::Everything)
                        .unwrap();
                }
                assert!(library.list_workspaces().is_empty());
                assert!(
                    !store.join("lineage").try_exists().unwrap(),
                    "forget={forget}"
                );
            }
        }

        /// An Everything reset of a workspace no server holds, whose store
        /// holds a settled record beside a journal of its own id, settles
        /// nothing: it is refused, naming the document once, and the pair
        /// stays at its names.
        #[test]
        fn an_unmounted_reset_leaves_a_settled_records_own_journal_and_is_refused() {
            for (kind, bytes) in own_journals() {
                let (config, root, workspace) = fixture();
                put(
                    &workspace,
                    Some(&settled(RecoveryState::Clean)),
                    Some(&bytes),
                );
                let record = live(&workspace, "json");
                let store = sessions(&workspace).root().to_path_buf();
                drop(workspace);
                let library = Library::open_at(config.path().join("config.toml")).unwrap();
                let refused = library.reset_workspace(root.path(), ResetMode::Everything);
                assert_eq!(
                    (at_name(&store, "json"), at_name(&store, "journal")),
                    (record, Some(bytes)),
                    "{kind}: the pair stays whole"
                );
                assert_eq!(
                    held(&refused),
                    (
                        strings(&["v1/documents/a.md.journal", "v1/documents/a.md.json"]),
                        strings(&["a.md"])
                    ),
                    "{kind}: the reset is refused"
                );
            }
        }
    }

    mod draft {
        use super::super::*;
        use super::fixture;
        use super::pair::{journal_over, live, named, put, ID, TEXTS};
        use chan_workspace::draft_hold;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// A draft whose publication succeeded and whose sync after it
        /// failed is not proven: the pair stays. A retry in this process
        /// syncs that draft again, makes no second one and removes the pair;
        /// a draft edited in between is left, and a new one is made.
        #[test]
        fn an_unproven_draft_keeps_the_pair_and_a_retry_proves_it_or_makes_another() {
            for edited in [false, true] {
                let (_config, _root, workspace) = fixture();
                let record = named(Some(ID));
                put(&workspace, Some(&record), Some(&journal_over(ID, &TEXTS).0));
                let failed = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&failed);
                draft_hold::on_step(
                    workspace.drafts_dir(),
                    draft_hold::DRAFTS_SYNCING,
                    move |_| {
                        seen.fetch_add(1, Ordering::SeqCst);
                        Err(std::io::Error::other("injected sync failure"))
                    },
                );
                let text = TEXTS[2];
                assert!(keep_as_draft(&workspace, &record, text, |_| {}).is_err());
                assert_eq!(failed.load(Ordering::SeqCst), 1, "the hook fired");
                assert!(
                    live(&workspace, "json").is_some() && live(&workspace, "journal").is_some()
                );
                let first = workspace.drafts_dir().join("recovered-a.md/draft.md");
                assert_eq!(std::fs::read_to_string(&first).unwrap(), text);
                if edited {
                    std::fs::write(&first, "edited").unwrap();
                }

                let notice = keep_as_draft(&workspace, &record, text, |_| {}).unwrap();
                let RecoveryNotice::Draft { draft, .. } = notice else {
                    panic!("a draft notice: {notice:?}");
                };
                let names: Vec<String> = workspace
                    .list_drafts()
                    .unwrap()
                    .into_iter()
                    .map(|draft| draft.name)
                    .collect();
                if edited {
                    assert_eq!(draft, "recovered-a.md-2");
                    assert_eq!(names, vec!["recovered-a.md", "recovered-a.md-2"]);
                    assert_eq!(std::fs::read_to_string(&first).unwrap(), "edited");
                    let made = workspace.drafts_dir().join("recovered-a.md-2/draft.md");
                    assert_eq!(std::fs::read_to_string(made).unwrap(), text);
                } else {
                    assert_eq!(draft, "recovered-a.md");
                    assert_eq!(names, vec!["recovered-a.md"]);
                }
                assert_eq!(
                    (live(&workspace, "json"), live(&workspace, "journal")),
                    (None, None)
                );
            }
        }

        /// Write `text` to the draft `name`'s primary through the draft file
        /// facade, as a page's save does: pinned for the write by the
        /// draft's lifetime ID `id`.
        fn write_draft(
            workspace: &Arc<Workspace>,
            name: &str,
            id: &str,
            text: &str,
        ) -> Result<(), ChanError> {
            let _pin = workspace.pin_draft(name, id)?;
            workspace
                .draft_files()?
                .write_text(&format!("{name}/draft.md"), id, text)
        }

        /// The names of the drafts of `workspace`.
        fn draft_names(workspace: &Workspace) -> Vec<String> {
            workspace
                .list_drafts()
                .unwrap()
                .into_iter()
                .map(|draft| draft.name)
                .collect()
        }

        /// A draft written through the draft file facade once its keep
        /// proved it and before its hold began, as by a page told of it, is
        /// not proven again under the hold: the pair stays. The next keep
        /// makes another draft, proven and held, and the pair goes.
        #[test]
        fn a_draft_written_before_its_hold_began_keeps_the_pair() {
            let (_config, _root, workspace) = fixture();
            let record = named(Some(ID));
            put(&workspace, Some(&record), Some(&journal_over(ID, &TEXTS).0));
            let text = TEXTS[2];
            let mut written = None;
            let kept = keep_as_draft(&workspace, &record, text, |notice| {
                if let RecoveryNotice::Draft {
                    draft, draft_id, ..
                } = notice
                {
                    written = Some(write_draft(&workspace, &draft, &draft_id, "edited"));
                }
            });
            assert!(
                matches!(written, Some(Ok(()))),
                "the write before the hold is taken: {written:?}"
            );
            assert!(kept.is_err(), "{kept:?}");
            assert!(
                live(&workspace, "json").is_some() && live(&workspace, "journal").is_some(),
                "the pair stays"
            );
            let first = workspace.drafts_dir().join("recovered-a.md/draft.md");
            assert_eq!(std::fs::read_to_string(&first).unwrap(), "edited");

            let notice = keep_as_draft(&workspace, &record, text, |_| {}).unwrap();
            let RecoveryNotice::Draft { draft, .. } = notice else {
                panic!("a draft notice: {notice:?}");
            };
            assert_eq!(draft, "recovered-a.md-2");
            let made = workspace.drafts_dir().join("recovered-a.md-2/draft.md");
            assert_eq!(std::fs::read_to_string(made).unwrap(), text);
            assert_eq!(
                (live(&workspace, "json"), live(&workspace, "journal")),
                (None, None)
            );
        }

        /// A draft whose lifecycle cannot be begun, a read or write through
        /// the draft file facade pinning it past the wait (`BusyDraft`),
        /// keeps the pair. Once the pin goes, the next keep proves the same
        /// draft, makes no second, and the pair goes.
        #[test]
        fn a_draft_whose_hold_cannot_begin_keeps_the_pair() {
            let (_config, _root, workspace) = fixture();
            let record = named(Some(ID));
            put(&workspace, Some(&record), Some(&journal_over(ID, &TEXTS).0));
            let text = TEXTS[2];
            let mut pinned = None;
            let kept = keep_as_draft(&workspace, &record, text, |notice| {
                if let RecoveryNotice::Draft {
                    draft, draft_id, ..
                } = notice
                {
                    pinned = Some(workspace.pin_draft(&draft, &draft_id));
                }
            });
            assert!(matches!(pinned, Some(Ok(_))), "the draft was pinned");
            assert!(matches!(kept, Err(ChanError::BusyDraft { .. })), "{kept:?}");
            assert!(
                live(&workspace, "json").is_some() && live(&workspace, "journal").is_some(),
                "the pair stays"
            );
            drop(pinned);

            let notice = keep_as_draft(&workspace, &record, text, |_| {}).unwrap();
            let RecoveryNotice::Draft { draft, .. } = notice else {
                panic!("a draft notice: {notice:?}");
            };
            assert_eq!(
                (draft.as_str(), draft_names(&workspace)),
                ("recovered-a.md", vec!["recovered-a.md".to_string()])
            );
            assert_eq!(
                (live(&workspace, "json"), live(&workspace, "journal")),
                (None, None)
            );
        }

        /// Take `names` with drafts this workspace object did not keep, as
        /// another program's or a person's would be.
        fn take_names(workspace: &Workspace, names: &[String]) {
            for name in names {
                workspace
                    .create_draft(name, "draft.md", "another text")
                    .unwrap();
            }
        }

        /// The name the answer proved, if it proved one.
        fn proven_name(kept: &KeptDraft) -> Option<&str> {
            match kept {
                KeptDraft::Proven { name, .. } => Some(name),
                _ => None,
            }
        }

        /// A text kept where its first two names are taken by drafts this
        /// workspace object did not keep is proven at the third, its primary
        /// named for its kind and holding the text, and the drafts at the
        /// taken names stay as they were.
        #[test]
        fn a_proven_draft_takes_the_first_name_no_other_draft_holds() {
            for (kind, path, base, primary) in [
                (RecoveryKind::Document, "a.md", "recovered-a.md", "draft.md"),
                (
                    RecoveryKind::Scene,
                    "d/b.excalidraw",
                    "recovered-d-b",
                    "recovered-d-b-3.excalidraw",
                ),
            ] {
                let (_config, _root, workspace) = fixture();
                take_names(&workspace, &[base.to_string(), format!("{base}-2")]);
                let kept = keep_draft_proven(&workspace, kind, path, "the text");
                let third = format!("{base}-3");
                let KeptDraft::Proven {
                    name,
                    primary: kept_primary,
                    id,
                } = kept
                else {
                    panic!("{kind:?}: a proven draft: {kept:?}");
                };
                assert_eq!(
                    (name.as_str(), kept_primary.as_str(), id),
                    (third.as_str(), primary, workspace.draft_id(&third).unwrap()),
                    "{kind:?}: (name, primary, lifetime ID)"
                );
                let drafts = workspace.drafts_dir();
                assert_eq!(
                    std::fs::read_to_string(drafts.join(&third).join(primary)).unwrap(),
                    "the text"
                );
                for taken in [base.to_string(), format!("{base}-2")] {
                    assert_eq!(
                        std::fs::read_to_string(drafts.join(taken).join("draft.md")).unwrap(),
                        "another text"
                    );
                }
                let mut names = draft_names(&workspace);
                names.sort();
                assert_eq!(names, vec![base.to_string(), format!("{base}-2"), third]);
            }
        }

        /// A text is tried at its first name and at the numbered names up
        /// to `-65`, and no further: with the first 64 taken it is proven at
        /// the last, and with all 65 taken the answer is that they are
        /// exhausted, naming the first, with no draft made.
        #[test]
        fn a_draft_tries_sixty_five_names_and_makes_nothing_once_all_are_taken() {
            let base = "recovered-a.md".to_string();
            let names = |count: u32| -> Vec<String> {
                std::iter::once(base.clone())
                    .chain((2..=count).map(|n| format!("{base}-{n}")))
                    .collect()
            };

            let (_config, _root, workspace) = fixture();
            take_names(&workspace, &names(64));
            let kept = keep_draft_proven(&workspace, RecoveryKind::Document, "a.md", "the text");
            assert_eq!(
                proven_name(&kept),
                Some("recovered-a.md-65"),
                "64 names taken: {kept:?}"
            );

            let (_config, _root, workspace) = fixture();
            take_names(&workspace, &names(65));
            let before = draft_names(&workspace);
            assert_eq!(before.len(), 65);
            let kept = keep_draft_proven(&workspace, RecoveryKind::Document, "a.md", "the text");
            assert!(
                matches!(&kept, KeptDraft::Exhausted { base: first } if *first == base),
                "65 names taken: {kept:?}"
            );
            assert_eq!(draft_names(&workspace), before, "no draft is made");
        }
    }
}

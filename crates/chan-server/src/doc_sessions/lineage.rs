//! Document versions and receipts live outside the recovery pair. Its
//! journal id selects an image, even when the journal itself is empty.
//! Only a clean file can select an image with no owner. The text never
//! comes from the cache.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use chan_workspace::sidecar_store::{CopyAside, Outcome, StrictRead};
use chan_workspace::{AtomicWriteKind, ChanError, SidecarStore};
use serde::{Deserialize, Serialize};

use super::changes::{changeset_cost, utf16_len, ChangeSetJson, Section, UpdateJson};
use super::journal::{self, sha256_hex};
use super::{mint_epoch, DOC_LOG_MAX_BYTES, DOC_LOG_MAX_UPDATES};
use crate::path_gate::moves::Carried;

pub(super) const MAX_VERSION: u64 = (1 << 53) - 1;
const MAX_RECORD: usize = 512 * 1024;
const MAX_RECEIPTS: usize = 1024;
const GRACE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

pub(in crate::path_gate) fn valid_client(client: &str) -> bool {
    (1..=64).contains(&client.len())
        && client
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn text_hash(text: &str) -> Option<String> {
    (text.len() <= journal::HASHED_TEXT_LIMIT).then(|| sha256_hex(text.as_bytes()))
}

fn encoded(value: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec(value).expect("lineage objects have string keys and JSON values")
}

fn invalid(reason: &str) -> ChanError {
    ChanError::Io(format!("document lineage: {reason}"))
}

/// A proved raw file, which may not be a head of this history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Checkpoint {
    pub version: Option<u64>,
    pub mtime_ns: Option<String>,
    pub size: u64,
    pub sha256: String,
}

impl Checkpoint {
    pub(super) fn new(version: Option<u64>, mtime_ns: Option<i64>, bytes: &[u8]) -> Self {
        Self {
            version,
            mtime_ns: mtime_ns.map(|n| n.to_string()),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        }
    }

    pub(super) fn matches(&self, bytes: &[u8]) -> bool {
        self.size == bytes.len() as u64 && self.sha256 == sha256_hex(bytes)
    }

    fn valid(&self, head: u64) -> bool {
        self.size <= MAX_VERSION
            && self.version.is_none_or(|v| v <= head)
            && self.mtime_ns.as_ref().is_none_or(|s| {
                s.parse::<i64>()
                    .is_ok_and(|n| n >= 0 && n.to_string() == *s)
            })
            && hex(&self.sha256, 64)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub seq: u64,
    pub last_version: u64,
    pub last_seen: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Eviction {
    pub client: String,
    pub post_version: u64,
}

/// The last checked successor of a move's file. A checkpoint can change
/// independently, for instance when a conflict's disk side is refreshed.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Renewal {
    intent_id: String,
    dev: Option<String>,
    id: String,
    len: String,
    sha256: String,
}

impl Renewal {
    pub(super) fn new(
        carried: &Carried,
        number: chan_workspace::FileNumber,
        proof: &Checkpoint,
    ) -> Self {
        Self {
            intent_id: carried.intent_id.clone(),
            dev: carried.landed.stamp().0.map(|n| n.to_string()),
            id: number.entry_id(),
            len: proof.size.to_string(),
            sha256: proof.sha256.clone(),
        }
    }

    fn valid(&self) -> bool {
        let decimal = |s: &str| s.parse::<u64>().is_ok_and(|n| n.to_string() == s);
        hex(&self.intent_id, 32)
            && decimal(&self.len)
            && hex(&self.sha256, 64)
            && match &self.dev {
                Some(dev) => decimal(dev) && decimal(&self.id),
                None => hex(&self.id, 32),
            }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Image {
    pub owner: Option<String>,
    pub id: String,
    pub version: u64,
    pub checkpoint: Option<Checkpoint>,
    pub receipts: BTreeMap<String, Receipt>,
    pub eviction_floor: u64,
    pub last_attach: u64,
    pub tail_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renewal: Option<Renewal>,
}

impl Image {
    pub(super) fn new(version: u64, checkpoint: Option<Checkpoint>) -> Self {
        Self {
            owner: None,
            id: mint_epoch(),
            version,
            checkpoint,
            receipts: BTreeMap::new(),
            eviction_floor: 0,
            last_attach: 0,
            tail_sha256: None,
            renewal: None,
        }
    }

    pub(super) fn renewed(&self, carried: &Carried) -> Option<chan_workspace::Landed> {
        let tag = self.renewal.as_ref()?;
        if tag.intent_id != carried.intent_id
            || tag.dev != carried.landed.stamp().0.map(|n| n.to_string())
        {
            return None;
        }
        carried.landed.renewed(&tag.id, &tag.len, &tag.sha256)
    }

    pub(super) fn vouched(&self, carried: &Carried) -> chan_workspace::Landed {
        self.renewed(carried)
            .unwrap_or_else(|| carried.landed.clone())
    }

    fn valid(&self) -> bool {
        let mut versions = BTreeSet::new();
        self.version <= MAX_VERSION
            && self.renewal.as_ref().is_none_or(Renewal::valid)
            && self.last_attach <= MAX_VERSION
            && hex(&self.id, 32)
            && self
                .owner
                .as_ref()
                .is_none_or(|s| s != &self.id && hex(s, 32))
            && self
                .checkpoint
                .as_ref()
                .is_none_or(|c| c.valid(self.version))
            && (self.owner.is_some()
                || self
                    .checkpoint
                    .as_ref()
                    .is_some_and(|c| c.version == Some(self.version)))
            && self
                .tail_sha256
                .as_ref()
                .is_none_or(|s| self.version != 0 && hex(s, 64))
            && self.receipts.len() <= MAX_RECEIPTS
            && self.eviction_floor <= self.version
            && self.receipts.iter().all(|(client, r)| {
                valid_client(client)
                    && (1..=MAX_VERSION).contains(&r.seq)
                    && (1..=self.version).contains(&r.last_version)
                    && versions.insert(r.last_version)
                    && r.last_seen <= MAX_VERSION
            })
    }

    pub(super) fn touch(&mut self, client: Option<&str>, now: u64) {
        self.last_attach = self.last_attach.max(now);
        if let Some(receipt) = client.and_then(|id| self.receipts.get_mut(id)) {
            receipt.last_seen = receipt.last_seen.max(now);
        }
    }

    /// A missing receipt only proves zero relative to a position at or
    /// above every eviction in this history.
    pub(super) fn landed(&self, client: &str, position: Option<u64>) -> Option<u64> {
        self.receipts.get(client).map(|r| r.seq).or_else(|| {
            (self.eviction_floor == 0 || position.is_some_and(|v| v >= self.eviction_floor))
                .then_some(0)
        })
    }

    /// Decide capacity before issuing any store operation. The choice is
    /// logged because startup grace and live attachments cannot be replayed.
    pub(super) fn admission(
        &self,
        client: &str,
        now: u64,
        started: u64,
        attached: impl Fn(&str) -> bool,
    ) -> Result<Option<Eviction>, Full> {
        if self.receipts.contains_key(client) || self.receipts.len() < MAX_RECEIPTS {
            return Ok(None);
        }
        if now.saturating_sub(started) < GRACE_MS {
            return Err(Full);
        }
        self.receipts
            .iter()
            .filter(|(c, r)| now.saturating_sub(r.last_seen) >= GRACE_MS && !attached(c))
            .min_by_key(|(c, r)| (r.last_seen, *c))
            .map(|(c, r)| {
                Some(Eviction {
                    client: c.clone(),
                    post_version: r.last_version,
                })
            })
            .ok_or(Full)
    }

    pub(super) fn evict(&mut self, client: &str) {
        let victim = self.receipts.remove(client).expect("verified receipt");
        self.eviction_floor = self.eviction_floor.max(victim.last_version);
    }

    /// Both recording and replay use the same structural checks. A sighting
    /// between writes can change the victim without changing its position.
    pub(super) fn advance(
        &mut self,
        head: u64,
        numbered: Option<(&str, u64, u64)>,
        seen_ms: u64,
        eviction: Option<&Eviction>,
    ) -> Result<(), &'static str> {
        if head <= self.version || head > MAX_VERSION {
            return Err("invalid document version");
        }
        if let Some((client, first, last)) = numbered {
            let previous = self.receipts.get(client);
            if !valid_client(client)
                || first == 0
                || last > MAX_VERSION
                || seen_ms > MAX_VERSION
                || last.checked_sub(first) != Some(head - self.version - 1)
                || previous.is_some_and(|r| first <= r.seq)
            {
                return Err("invalid document receipt");
            }
            let last_seen = previous.map_or(seen_ms, |r| seen_ms.max(r.last_seen));
            if self.receipts.len() == MAX_RECEIPTS && previous.is_none() {
                let victim = eviction.ok_or("missing document receipt eviction")?;
                if !(1..=self.version).contains(&victim.post_version)
                    || self
                        .receipts
                        .get(&victim.client)
                        .is_none_or(|r| r.last_version != victim.post_version)
                {
                    return Err("invalid document receipt eviction");
                }
                self.evict(&victim.client);
            } else if eviction.is_some() {
                return Err("unexpected document receipt eviction");
            }
            self.receipts.insert(
                client.to_owned(),
                Receipt {
                    seq: last,
                    last_version: head,
                    last_seen,
                },
            );
        } else if eviction.is_some() {
            return Err("unnumbered document receipt eviction");
        }
        self.version = head;
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Full;

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Envelope {
    format: u8,
    images: Vec<Image>,
    sha256: String,
}

/// The compact representation is canonical, including the order of client
/// ids. Comparing it on read also refuses duplicate client keys, which a
/// map decoder alone would silently collapse.
impl Envelope {
    fn new(images: Vec<Image>) -> Self {
        Self {
            format: 1,
            sha256: sha256_hex(&encoded(&images)),
            images,
        }
    }

    fn valid(&self) -> bool {
        (1..=2).contains(&self.images.len())
            && self.images.iter().all(Image::valid)
            && (self.images.len() == 1 || self.images[0].owner != self.images[1].owner)
            && self.sha256 == sha256_hex(&encoded(&self.images))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct LoggedUpdate {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    pub changes: ChangeSetJson,
    pub hash: Option<String>,
    #[serde(skip)]
    cost: usize,
    #[serde(skip)]
    encoded_len: usize,
}

impl LoggedUpdate {
    pub(super) fn new(update: UpdateJson, seq: Option<u64>, hash: Option<String>) -> Self {
        let mut entry = Self {
            client_id: update.client_id,
            seq,
            changes: update.changes,
            hash,
            cost: 0,
            encoded_len: 0,
        };
        entry.measure();
        entry
    }

    /// A cached update has no source text to apply it to. Its input and
    /// output still have to join its neighbors in UTF-16 coordinates.
    fn spans(&self) -> Option<(u64, u64)> {
        let (mut old, mut new) = (0_u64, 0_u64);
        for section in &self.changes.sections {
            match section {
                Section::Retain(n) => {
                    old = old.checked_add(*n)?;
                    new = new.checked_add(*n)?;
                }
                Section::Edit { del, lines } => {
                    old = old.checked_add(*del)?;
                    new = new.checked_add(lines.len().saturating_sub(1) as u64)?;
                    for line in lines {
                        new = new.checked_add(utf16_len(line))?;
                    }
                }
            }
        }
        (old <= MAX_VERSION && new <= MAX_VERSION).then_some((old, new))
    }

    fn measure(&mut self) {
        self.cost = changeset_cost(&self.changes) + self.client_id.len();
        // An oversize update gets evicted immediately. Do not allocate a
        // second document to measure it.
        self.encoded_len = if self.cost > DOC_LOG_MAX_BYTES {
            DOC_LOG_MAX_BYTES + 1
        } else {
            encoded(self).len()
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tail {
    pub base: u64,
    pub base_hash: Option<String>,
    pub entries: VecDeque<Arc<LoggedUpdate>>,
    cost: usize,
    bytes: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache<T> {
    format: u8,
    id: String,
    base: u64,
    base_hash: Option<String>,
    entries: Vec<T>,
    sha256: String,
}

impl<T: Serialize> Cache<T> {
    fn digest(&self) -> String {
        sha256_hex(&encoded(&(
            self.format,
            &self.id,
            self.base,
            &self.base_hash,
            &self.entries,
        )))
    }
}

impl Tail {
    pub(super) fn new(base: u64, text: &str) -> Self {
        Self {
            base,
            base_hash: text_hash(text),
            entries: VecDeque::new(),
            cost: 0,
            bytes: 0,
        }
    }

    pub(super) fn hash(&self, version: u64) -> Option<&str> {
        match version.checked_sub(self.base)? {
            0 => self.base_hash.as_deref(),
            n => self
                .entries
                .get(usize::try_from(n - 1).ok()?)?
                .hash
                .as_deref(),
        }
    }

    fn encoded_len(&self) -> usize {
        // Count separators, the decimal base, and either null or a quoted
        // hex digest. Id and checksum widths never vary.
        const FIXED: usize =
            br#"{"format":1,"id":"","base":,"base_hash":,"entries":[],"sha256":""}"#.len()
                + 32
                + 64;
        FIXED
            + self.base.checked_ilog10().unwrap_or(0) as usize
            + 1
            + if self.base_hash.is_some() { 66 } else { 4 }
            + self.entries.len().saturating_sub(1)
            + self.bytes
    }

    pub(super) fn push(&mut self, entry: Arc<LoggedUpdate>) {
        self.cost += entry.cost;
        self.bytes += entry.encoded_len;
        self.entries.push_back(entry);
        while self.entries.len() > DOC_LOG_MAX_UPDATES
            || self.cost > DOC_LOG_MAX_BYTES
            || self.encoded_len() > DOC_LOG_MAX_BYTES
        {
            let removed = self
                .entries
                .pop_front()
                .expect("only a nonempty tail exceeds its budget");
            self.base += 1;
            self.base_hash.clone_from(&removed.hash);
            self.cost -= removed.cost;
            self.bytes -= removed.encoded_len;
        }
    }

    pub(super) fn encode(&self, id: &str) -> Option<Vec<u8>> {
        if self.entries.is_empty() {
            return None;
        }
        let mut cache = Cache {
            format: 1,
            id: id.to_owned(),
            base: self.base,
            base_hash: self.base_hash.clone(),
            entries: self.entries.iter().map(Arc::as_ref).collect(),
            sha256: String::new(),
        };
        cache.sha256 = cache.digest();
        let bytes = encoded(&cache);
        debug_assert_eq!(bytes.len(), self.encoded_len());
        Some(bytes)
    }

    fn decode(bytes: &[u8], image: &Image, head_hash: Option<&str>, head_len: u64) -> Option<Self> {
        if bytes.len() > DOC_LOG_MAX_BYTES || sha256_hex(bytes) != *image.tail_sha256.as_ref()? {
            return None;
        }
        let cache: Cache<LoggedUpdate> = serde_json::from_slice(bytes).ok()?;
        if cache.format != 1
            || cache.id != image.id
            || cache.entries.is_empty()
            || cache.entries.len() > DOC_LOG_MAX_UPDATES
            || cache.base.checked_add(cache.entries.len() as u64) != Some(image.version)
            || cache.base_hash.as_ref().is_some_and(|h| !hex(h, 64))
            || cache.entries.last()?.hash.as_deref() != head_hash
            || cache.sha256 != cache.digest()
            || encoded(&cache) != bytes
        {
            return None;
        }
        let mut tail = Self {
            base: cache.base,
            base_hash: cache.base_hash,
            entries: VecDeque::new(),
            cost: 0,
            bytes: 0,
        };
        let mut end = None;
        for mut entry in cache.entries {
            let (old, new) = entry.spans()?;
            if end.is_some_and(|len| len != old)
                || entry.seq.is_some_and(|n| {
                    !(1..=MAX_VERSION).contains(&n) || !valid_client(&entry.client_id)
                })
                || entry.hash.as_ref().is_some_and(|h| !hex(h, 64))
            {
                return None;
            }
            end = Some(new);
            entry.measure();
            tail.push(Arc::new(entry));
        }
        (tail.base == cache.base && end == Some(head_len)).then_some(tail)
    }
}

/// Only the recovery record selects a dirty image. In particular an old
/// record without a journal id is not a selector for the clean image.
#[derive(Clone, Copy, Debug)]
pub(super) enum Selector<'a> {
    Clean,
    Pair {
        journal: Option<&'a str>,
        version: u64,
    },
}

#[derive(Debug)]
pub(super) struct Key {
    pub record: String,
    pub tail: String,
}

#[derive(Debug)]
pub(super) enum Metadata {
    Missing,
    Damaged,
    Images(Vec<Image>),
}

impl Metadata {
    pub(super) fn select(self, selector: Selector<'_>) -> Option<Image> {
        let Self::Images(images) = self else {
            return None;
        };
        images.into_iter().find(|image| match selector {
            Selector::Clean => image.owner.is_none(),
            Selector::Pair {
                journal: Some(id),
                version,
            } => image.owner.as_deref() == Some(id) && image.version == version,
            Selector::Pair { journal: None, .. } => false,
        })
    }
}

impl Key {
    pub(super) fn new(path: &str) -> Result<Self, ChanError> {
        let path = chan_workspace::fs_ops::validate_rel(path)?;
        let path = chan_workspace::fs_ops::rel_path_text(&path);
        let mut dir = String::from("lineage");
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            dir.push_str(if parts.peek().is_some() { "/d/" } else { "/f/" });
            dir.push_str(part);
        }
        Ok(Self {
            record: format!("{dir}/record"),
            tail: format!("{dir}/tail"),
        })
    }

    pub(super) fn read(&self, store: &SidecarStore) -> Result<Metadata, ChanError> {
        let bytes = match store.read_strict(&self.record, MAX_RECORD as u64)? {
            StrictRead::Absent => return Ok(Metadata::Missing),
            StrictRead::NotRegular(_) => return Err(invalid("record is not a regular file")),
            StrictRead::OverBound { .. } => return Err(invalid("record exceeds read bound")),
            StrictRead::Bytes(bytes) => bytes,
        };
        #[derive(Deserialize)]
        struct Header {
            format: u64,
        }
        if let Ok(header) = serde_json::from_slice::<Header>(&bytes) {
            if header.format > 1 {
                return Err(invalid("unsupported record format"));
            }
        }
        match serde_json::from_slice::<Envelope>(&bytes) {
            Ok(record) if record.format == 1 && record.valid() && encoded(&record) == bytes => {
                Ok(Metadata::Images(record.images))
            }
            _ => Ok(Metadata::Damaged),
        }
    }

    pub(super) fn quarantine(&self, store: &SidecarStore) -> Result<(), ChanError> {
        let aside = format!("lineage/bad/{}/record", mint_epoch());
        match store.copy_aside(&self.record, &aside) {
            CopyAside::Done(saved) => {
                tracing::warn!(record = self.record, %saved, "preserved malformed document lineage");
                store.remove_reported(&self.record).into_result()
            }
            CopyAside::NotDone(e) | CopyAside::Unknown(e) => Err(e),
            CopyAside::SourceAbsent => Err(invalid("record disappeared during preservation")),
        }
    }

    pub(super) fn load_tail(&self, store: &SidecarStore, image: &Image, text: &str) -> Tail {
        let empty = Tail::new(image.version, text);
        if image.tail_sha256.is_some() {
            if let Ok(StrictRead::Bytes(bytes)) =
                store.read_strict(&self.tail, DOC_LOG_MAX_BYTES as u64)
            {
                if let Some(tail) =
                    Tail::decode(&bytes, image, empty.base_hash.as_deref(), utf16_len(text))
                {
                    return tail;
                }
            }
        }
        empty
    }

    /// Durably retain the old selector until the recovery record names
    /// the replacement. A clean-to-clean write has only one possible owner.
    pub(super) fn publish(
        &self,
        store: &SidecarStore,
        old: Option<&Image>,
        next: Option<&Image>,
    ) -> Outcome<()> {
        let images: Vec<_> = old.into_iter().chain(next).cloned().collect();
        if images.is_empty() {
            return store.remove_reported(&self.record);
        }
        let envelope = Envelope::new(images);
        if !envelope.valid() {
            return Outcome::NotDone(invalid("invalid image"));
        }
        let bytes = encoded(&envelope);
        if bytes.len() > MAX_RECORD {
            return Outcome::NotDone(invalid("record exceeds write bound"));
        }
        match store.publish_record(&self.record, AtomicWriteKind::Bytes, |sink| {
            sink.write_chunk(&bytes)
        }) {
            Outcome::Done(_) => Outcome::Done(()),
            Outcome::NotDone(e) => Outcome::NotDone(e),
            Outcome::Unknown(e) => Outcome::Unknown(e),
        }
    }
}

impl Tail {
    #[cfg(test)]
    pub(super) fn encoded_entries_len(&self) -> usize {
        self.bytes
    }

    /// Apply exactly the verified suffix of the selected recovery record.
    /// The caller works on a private image and discards it on any error.
    pub(super) fn replay(
        &mut self,
        image: &mut Image,
        suffix: Vec<journal::Batch>,
    ) -> Result<(), &'static str> {
        for batch in suffix {
            let end = image
                .version
                .checked_add(batch.updates.len() as u64)
                .filter(|&v| v <= MAX_VERSION)
                .ok_or("version overflow")?;
            let first = batch.sequences.first().ok_or("empty journal batch")?;
            let numbered = if let Some(first) = first {
                let client = &batch.updates[0].client_id;
                let last = first
                    .checked_add(batch.updates.len() as u64 - 1)
                    .filter(|&n| n <= MAX_VERSION)
                    .ok_or("sequence overflow")?;
                if batch.sighting.seen_ms.is_none()
                    || !batch.updates.iter().all(|u| u.client_id == *client)
                    || !batch
                        .sequences
                        .iter()
                        .copied()
                        .eq((*first..=last).map(Some))
                {
                    return Err("inconsistent numbered journal batch");
                }
                Some((client.as_str(), *first, last))
            } else {
                if batch.sighting.seen_ms.is_some()
                    || batch.sequences.iter().any(Option::is_some)
                    || batch
                        .updates
                        .iter()
                        .any(|u| image.receipts.contains_key(&u.client_id))
                {
                    return Err("inconsistent unnumbered journal batch");
                }
                None
            };
            image.advance(
                end,
                numbered,
                batch.sighting.seen_ms.unwrap_or(0),
                batch.sighting.eviction.as_ref(),
            )?;
            let mut hash = batch.hash;
            let count = batch.updates.len();
            for (i, (update, seq)) in batch.updates.into_iter().zip(batch.sequences).enumerate() {
                let final_hash = if i + 1 == count { hash.take() } else { None };
                self.push(Arc::new(LoggedUpdate::new(update, seq, final_hash)));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_workspace::Library;

    fn retain(client: &str, count: u64) -> UpdateJson {
        UpdateJson {
            client_id: client.to_owned(),
            changes: ChangeSetJson {
                sections: vec![Section::Retain(count)],
            },
        }
    }

    fn clean(version: u64) -> Image {
        Image::new(
            version,
            Some(Checkpoint::new(Some(version), Some(100), b"a")),
        )
    }

    #[test]
    fn images_are_selected_only_by_the_recovery_owner_and_base_version() {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let ws = library.open_workspace(root.path()).unwrap();
        let store = ws.editor_sessions().unwrap();
        let key = Key::new("a/b.md").unwrap();
        assert_eq!(key.record, "lineage/d/a/f/b.md/record");
        assert_eq!(key.tail, "lineage/d/a/f/b.md/tail");
        assert!(Key::new("../a").is_err());
        let old = clean(6);
        let mut candidate = old.clone();
        let owner = journal::new_id();
        candidate.owner = Some(owner.clone());
        candidate.version = 7;
        key.publish(store, Some(&old), Some(&candidate))
            .into_result()
            .unwrap();
        let read = |selector| key.read(store).unwrap().select(selector);
        assert_eq!(read(Selector::Clean), Some(old.clone()));
        assert_eq!(
            read(Selector::Pair {
                journal: None,
                version: 6
            }),
            None
        );
        assert_eq!(
            read(Selector::Pair {
                journal: Some(&owner),
                version: 6
            }),
            None
        );
        assert_eq!(
            read(Selector::Pair {
                journal: Some(&owner),
                version: 7
            }),
            Some(candidate.clone())
        );
        assert!(matches!(
            key.publish(store, Some(&old), Some(&old)),
            Outcome::NotDone(_)
        ));
        let put = |bytes: &[u8]| {
            store
                .publish_record(&key.record, AtomicWriteKind::Bytes, |s| {
                    s.write_chunk(bytes)
                })
                .into_result()
                .unwrap()
        };
        put(br#"{"format":2}"#);
        assert!(key.read(store).is_err());
        let mut damaged = Envelope::new(vec![old]);
        damaged.sha256.clear();
        put(&encoded(&damaged));
        assert!(matches!(key.read(store), Ok(Metadata::Damaged)));
        key.quarantine(store).unwrap();
        assert!(matches!(key.read(store), Ok(Metadata::Missing)));
        assert_eq!(store.list("lineage/bad").unwrap().records.len(), 1);
    }

    #[test]
    fn tail_length_includes_escaping_header_and_departing_hash() {
        let mut image = clean(0);
        let mut tail = Tail::new(0, "a");
        for i in 1..=513 {
            let hash = if i == 1 { None } else { text_hash("a") };
            tail.push(Arc::new(LoggedUpdate::new(retain("c", 1), Some(i), hash)));
        }
        assert_eq!(tail.entries.len(), 512);
        assert_eq!(tail.base, 1);
        assert_eq!(tail.hash(1), None);
        assert_eq!(tail.hash(2), text_hash("a").as_deref());
        image.version = 513;
        let bytes = tail.encode(&image.id).unwrap();
        assert_eq!(tail.encoded_len(), bytes.len());
        image.tail_sha256 = Some(sha256_hex(&bytes));
        assert_eq!(
            Tail::decode(&bytes, &image, text_hash("a").as_deref(), 1),
            Some(tail.clone())
        );
        assert!(Tail::decode(&bytes, &image, text_hash("b").as_deref(), 1).is_none());
        assert!(Tail::decode(
            &bytes[..bytes.len() - 1],
            &image,
            text_hash("a").as_deref(),
            1
        )
        .is_none());
        let update = UpdateJson {
            client_id: "client".into(),
            changes: ChangeSetJson {
                sections: vec![Section::Edit {
                    del: 1,
                    lines: vec!["\t".repeat(DOC_LOG_MAX_BYTES / 2)],
                }],
            },
        };
        tail.push(Arc::new(LoggedUpdate::new(update, None, text_hash("new"))));
        assert_eq!(tail.base, 514);
        assert_eq!(tail.hash(514), text_hash("new").as_deref());
        assert!(tail.encode(&image.id).is_none());
    }

    #[test]
    fn image_requires_safe_sizes_times_and_distinct_receipt_versions() {
        let mut image = clean(2);
        image.receipts.insert(
            "a".into(),
            Receipt {
                seq: 1,
                last_version: 2,
                last_seen: MAX_VERSION,
            },
        );
        image.last_attach = MAX_VERSION;
        image.checkpoint.as_mut().unwrap().size = MAX_VERSION;
        assert!(image.valid());
        let mut invalid = image.clone();
        invalid.checkpoint.as_mut().unwrap().size += 1;
        assert!(!invalid.valid());
        let mut invalid = image.clone();
        invalid.last_attach += 1;
        assert!(!invalid.valid());
        let mut invalid = image.clone();
        invalid.receipts.get_mut("a").unwrap().last_seen += 1;
        assert!(!invalid.valid());
        image
            .receipts
            .insert("b".into(), image.receipts["a"].clone());
        assert!(!image.valid());
    }

    #[test]
    fn replay_requires_a_safe_sighting_only_on_numbered_updates() {
        let replay = |seq, seen_ms| {
            let batch = journal::Batch {
                updates: vec![retain("a", 1)],
                sequences: vec![seq],
                hash: text_hash("a"),
                sighting: journal::Sighting {
                    seen_ms,
                    eviction: None,
                },
            };
            Tail::new(0, "a").replay(&mut clean(0), vec![batch])
        };
        replay(None, None).unwrap();
        replay(Some(1), Some(MAX_VERSION)).unwrap();
        assert!(replay(None, Some(0)).is_err());
        assert!(replay(Some(1), Some(MAX_VERSION + 1)).is_err());
    }

    #[test]
    fn receipt_capacity_respects_sightings_restart_and_active_handles() {
        let mut image = clean(0);
        for n in 0..1024 {
            let c = format!("c{n:04}");
            image.advance(n + 1, Some((&c, 1, 1)), 10, None).unwrap();
        }
        assert_eq!(image.landed("new", None), Some(0));
        assert_eq!(
            image.admission("new", GRACE_MS + 9, 0, |_| false),
            Err(Full)
        );
        assert_eq!(
            image.admission("new", GRACE_MS + 10, 11, |_| false),
            Err(Full)
        );
        assert_eq!(
            image.admission("new", GRACE_MS + 10, 10, |_| true),
            Err(Full)
        );
        assert_eq!(image.admission("c0001", 1, 9, |_| true), Ok(None));
        let mut saved = image.clone();
        image.touch(Some("c0000"), 11);
        image.touch(Some("c0000"), 1);
        let victim = image
            .admission("new", GRACE_MS + 10, 10, |c| c == "c0001")
            .unwrap()
            .unwrap();
        assert_eq!(
            victim,
            Eviction {
                client: "c0002".into(),
                post_version: 3
            }
        );
        for bad in [
            None,
            Some(Eviction {
                client: "c0002".into(),
                post_version: 2,
            }),
            Some(Eviction {
                client: "absent".into(),
                post_version: 3,
            }),
        ] {
            assert!(saved
                .advance(1025, Some(("new", 7, 7)), GRACE_MS + 10, bad.as_ref())
                .is_err());
            assert_eq!(saved.receipts.len(), 1024);
        }
        // Replay has neither the touch nor the live handle.
        saved
            .advance(1025, Some(("new", 7, 7)), GRACE_MS + 10, Some(&victim))
            .unwrap();
        assert_eq!(saved.landed("new", None), Some(7));
        assert_eq!(saved.landed("c0002", None), None);
        assert_eq!(saved.landed("c0002", Some(2)), None);
        assert_eq!(saved.landed("c0002", Some(3)), Some(0));
        assert_eq!(saved.landed("c0002", Some(4)), Some(0));
        assert!(saved.advance(1026, Some(("new", 7, 7)), 0, None).is_err());
        assert!(saved.advance(1027, Some(("new", 8, 10)), 0, None).is_err());
        assert!(saved.advance(1027, Some(("new", 12, 13)), 0, None).is_ok());
        assert_eq!(saved.receipts["new"].last_seen, GRACE_MS + 10);
    }

    #[test]
    fn replay_rebuilds_the_log_from_the_record_when_the_cache_is_missing() {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let ws = library.open_workspace(root.path()).unwrap();
        let store = ws.editor_sessions().unwrap();
        let key = Key::new("a.md").unwrap();
        let id = journal::new_id();
        let mut image = clean(2);
        image.owner = Some(id.clone());
        image.tail_sha256 = Some("0".repeat(64));
        let text = "a";
        let mut log = key.load_tail(store, &image, text);
        let mut bytes = journal::start(&id, 2).unwrap();
        let frame = journal::accepted_batch(
            2,
            &[retain("a", 1), retain("a", 1)],
            text,
            Some(9),
            journal::Sighting {
                seen_ms: Some(100),
                eviction: None,
            },
        )
        .unwrap();
        bytes.extend_from_slice(&frame);
        bytes.extend_from_slice(&frame[..frame.len() - 1]);
        let view = journal::RecordView {
            journal: Some(&id),
            version: 2,
            text,
            len16: utf16_len(text),
            write_budget: 2097152,
            conflicted: false,
            intent: None,
        };
        let journal::Judgement::Replayed(head) = journal::judge(&bytes, Some(&view)) else {
            panic!("valid prefix")
        };
        assert_eq!(head.version, 4);
        let mut broken = head.suffix.clone();
        broken[0].sequences[1] = Some(11);
        assert!(log.clone().replay(&mut image.clone(), broken).is_err());
        log.replay(&mut image, head.suffix).unwrap();
        assert_eq!(log.hash(2), text_hash(text).as_deref());
        assert_eq!(log.hash(3), None);
        assert_eq!(log.hash(4), text_hash(text).as_deref());
        assert_eq!(image.landed("a", None), Some(10));
        assert_eq!(log.entries[0].seq, Some(9));
        assert_eq!(log.entries[1].seq, Some(10));
    }
}

/// One consistent state capture. The selected base image can lag this
/// head while complete journal batches extend it.
#[derive(Clone)]
pub(super) struct History {
    pub image: Image,
    pub tail: Tail,
}

use super::recovery::{self, RecoveryKind, RecoveryRecord, RecoveryState, Stored};
use chan_workspace::Workspace;

impl History {
    pub(super) fn read(
        workspace: &Workspace,
        index: &index::Index,
        path: &str,
        selector: Selector<'_>,
        text: &str,
    ) -> Result<Option<Self>, ChanError> {
        let key = Key::new(path)?;
        let Some(store) = recovery::existing_store(workspace)? else {
            return Ok(None);
        };
        let metadata = key.read(&store)?;
        if matches!(metadata, Metadata::Damaged) {
            let writer = workspace.editor_sessions()?;
            key.quarantine(writer)?;
            index.preserved(path);
            if matches!(selector, Selector::Clean) && recovery::pair_absent(writer, path)? {
                match writer.remove_reported(&key.tail).into_result() {
                    Ok(()) => index.forgotten(path),
                    Err(error) => tracing::warn!(path, %error, "orphan document cache retained"),
                }
            }
            return Ok(None);
        }
        Ok(metadata.select(selector).map(|image| Self {
            tail: key.load_tail(&store, &image, text),
            image,
        }))
    }

    /// Only the recovery record on disk can select the old image. In
    /// particular an append has advanced the live head past that image.
    fn selected(
        workspace: &Workspace,
        store: &SidecarStore,
        path: &str,
        key: &Key,
        stabilize: bool,
    ) -> Result<Option<Image>, ChanError> {
        let record = match recovery::read(workspace, RecoveryKind::Document, path)? {
            Stored::Record(record) => Some(record),
            Stored::Missing | Stored::Skipped => None,
            Stored::Unreadable(error) | Stored::Unusable(error) => return Err(error),
        };
        if stabilize {
            let marker;
            let actual = match &record {
                Some(record) => record,
                None => {
                    marker = super::empty_record(path);
                    &marker
                }
            };
            recovery::store_reported(workspace, actual).into_result()?;
        }
        let selector = match &record {
            Some(record)
                if matches!(
                    record.lifecycle,
                    RecoveryState::Dirty | RecoveryState::Conflicted { .. }
                ) =>
            {
                Selector::Pair {
                    journal: record.journal.as_deref(),
                    version: record.authority.version,
                }
            }
            _ => Selector::Clean,
        };
        let metadata = key.read(store)?;
        if matches!(metadata, Metadata::Damaged) {
            return Err(invalid("damaged selector"));
        }
        Ok(metadata.select(selector))
    }

    /// Publish a full generation. The old selector and cache still work
    /// if the record switch fails. The cache is never used as authority.
    pub(super) fn store(
        &self,
        workspace: &Workspace,
        index: &index::Index,
        record: &RecoveryRecord,
        stabilize: bool,
    ) -> Outcome<()> {
        if self.image.version != record.authority.version || record.journal.is_none() {
            return Outcome::NotDone(invalid("inconsistent document generation"));
        }
        self.switch(
            workspace,
            index,
            &record.path,
            record.journal.as_deref(),
            stabilize,
            || recovery::store_reported(workspace, record),
        )
    }

    /// Strip any stale clean fallback before the recovery name is
    /// invalidated. A crash on either side then selects only the original
    /// pair or no history at all. The caller holds the path and slot.
    pub(super) fn retire_pair(
        workspace: &Workspace,
        index: &index::Index,
        path: &str,
        invalidate: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<()> {
        Self::retire_with(workspace, index, path, invalidate, Outcome::Unknown)
    }

    /// Once invalidation commits, no remaining image can name a clean
    /// generation. A live slot can retry cleanup independently of that
    /// decision. A cold caller must fence the key until retirement finishes.
    pub(super) fn retire_with(
        workspace: &Workspace,
        index: &index::Index,
        path: &str,
        invalidate: impl FnOnce() -> Outcome<()>,
        cleanup_failed: impl FnOnce(ChanError) -> Outcome<()>,
    ) -> Outcome<()> {
        let key = match Key::new(path) {
            Ok(key) => key,
            Err(e) => return Outcome::NotDone(e),
        };
        let store = match recovery::existing_store(workspace) {
            Ok(Some(_)) => match workspace.editor_sessions() {
                Ok(store) => store,
                Err(e) => return Outcome::NotDone(e),
            },
            Ok(None) => return invalidate(),
            Err(e) => return Outcome::NotDone(e),
        };
        let selected = match Self::selected(workspace, store, path, &key, false) {
            Ok(image) => image.filter(|image| image.owner.is_some()),
            Err(e) => return Outcome::NotDone(e),
        };
        let remove = || {
            let tail = store.remove_reported(&key.tail);
            if !matches!(tail, Outcome::Done(())) {
                return tail;
            }
            index.cache_removed(path);
            store.remove_reported(&key.record)
        };
        // A selected pair needs its image until invalidation. Without
        // one, retire the stale clean fallback before releasing the pair.
        let staged = match &selected {
            Some(image) => key.publish(store, Some(image), None),
            None => remove(),
        };
        if !matches!(staged, Outcome::Done(())) {
            return staged;
        }
        let switched = invalidate();
        if !matches!(switched, Outcome::NotDone(_)) || selected.is_none() {
            index.select_epoch(path, None);
        }
        if !matches!(switched, Outcome::Done(())) {
            return switched;
        }
        if selected.is_some() {
            if let Err(e) = remove().into_result() {
                index.retirement_owed(path);
                return cleanup_failed(e);
            }
        }
        index.protect(path, false);
        if recovery::pair_absent(store, path).unwrap_or(false) {
            index.forgotten(path);
        }
        Outcome::Done(())
    }

    pub(super) fn clean(
        &self,
        workspace: &Workspace,
        index: &index::Index,
        path: &str,
        invalidate: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<()> {
        self.switch(workspace, index, path, None, false, invalidate)
    }

    pub(super) fn repair_clean(
        &self,
        workspace: &Workspace,
        index: &index::Index,
        path: &str,
        invalidate: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<()> {
        self.switch(workspace, index, path, None, true, invalidate)
    }

    fn switch(
        &self,
        workspace: &Workspace,
        index: &index::Index,
        path: &str,
        owner: Option<&str>,
        stabilize: bool,
        select: impl FnOnce() -> Outcome<()>,
    ) -> Outcome<()> {
        let setup = || {
            let key = Key::new(path)?;
            let store = workspace.editor_sessions()?;
            let old = Self::selected(workspace, store, path, &key, stabilize)?;
            let bytes = self.tail.encode(&self.image.id);
            let res = index.reserve(store, path, bytes.as_ref().map_or(0, Vec::len))?;
            Ok((store, key, old, bytes, res))
        };
        let (store, key, old, bytes, mut reservation) = match setup() {
            Ok(setup) => setup,
            Err(error) => return Outcome::NotDone(error),
        };
        let mut image = self.image.clone();
        image.owner = owner.map(str::to_owned);
        image.last_attach = image.last_attach.max(index.last_attach(path));
        let bytes = bytes.filter(|_| reservation.keep_tail());
        image.tail_sha256 = bytes.as_deref().map(sha256_hex);
        let old = old.filter(|old| owner.is_some() || old.owner.is_some());
        let staged = key.publish(store, old.as_ref(), Some(&image));
        reservation.record(&staged, image.last_attach);
        if !matches!(staged, Outcome::Done(())) {
            return staged;
        }
        let outcome = select();
        match &outcome {
            Outcome::Done(()) => index.select_epoch(path, Some(&image.id)),
            Outcome::Unknown(_) => index.select_epoch(path, None),
            Outcome::NotDone(_) => {}
        }
        if matches!(outcome, Outcome::Done(())) {
            // If an uncertain invalidation took, its null owner had to
            // survive until the repair record selected this generation.
            // It must never identify a later file after the pair goes.
            if stabilize && owner.is_some() && old.is_some_and(|old| old.owner.is_none()) {
                if let Err(error) = key.publish(store, None, Some(&image)).into_result() {
                    return Outcome::Unknown(error);
                }
            }
            index.protect(path, false);
            let cache = match bytes {
                Some(bytes) => store.replace_cache(&key.tail, &bytes),
                None => store.remove_reported(&key.tail),
            };
            reservation.cache(&cache);
            if matches!(cache, Outcome::Unknown(_)) {
                if let Err(error) = reservation.recheck_tail(store) {
                    tracing::warn!(path,%error,"document cache size is uncertain");
                }
            }
        }
        outcome
    }
}

/// Workspace-wide admission and retirement. A claim or reservation, never
/// the mutex, spans the blocking work it authorizes.
pub(super) mod index {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use chan_workspace::sidecar_store::{Outcome, StrictRead, RECOVERY_RECORDS};
    use chan_workspace::{ChanError, Look, SidecarStore, Workspace, WorkspacePath};

    use super::super::recovery::{self, GoneFiles};
    use super::{invalid, Key, Metadata, RecoveryKind, RecoveryState, Selector, Stored};
    use crate::path_gate::moves::filter::{Coverage, Entries};
    use crate::path_gate::{moves, under, Busy, FenceOwner, Fences, OwnedFences};

    const KEY_LIMIT: usize = 10_000;
    const BYTE_LIMIT: u128 = 128 * 1024 * 1024;

    /// The rows behind a lock of their own, and the tenant's fences, which
    /// hold the prefix claims ([`Claim`]) the rows are checked against. The
    /// state lock comes first where both are taken.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Index {
        state: Arc<Mutex<State>>,
        fences: Arc<Fences>,
    }

    #[derive(Debug, Default)]
    struct State {
        rows: BTreeMap<String, Row>,
        version: u64,
        complete: bool,
        scanning: bool,
        keys: usize,
        // Inventory also counts over-limit files, whose stat is a u64.
        bytes: u128,
    }

    #[derive(Debug, Default)]
    struct Row {
        stored: bool,
        selected_epoch: Option<String>,
        // Recovery protects a logical history even between its two names.
        recovery: Option<Coverage>,
        tail_bytes: u64,
        last_attach: u64,
        pins: usize,
        debt: bool,
        // A retry must finish removing a retired selector, never republish it.
        retiring: bool,
        damaged: bool,
        claimed: bool,
        // The old cache stays charged through a replacement that shrinks it.
        pending: Option<u64>,
    }

    impl Row {
        fn charge(&self) -> (usize, u128) {
            (
                usize::from(self.stored || self.pending.is_some() || self.recovery.is_some()),
                u128::from(self.tail_bytes.max(self.pending.unwrap_or(0))),
            )
        }

        fn available(&self) -> bool {
            self.stored
                && self.pins == 0
                && !self.debt
                && !self.retiring
                && !self.damaged
                && !self.claimed
                && self.recovery.is_none()
                && self.pending.is_none()
        }
    }

    impl State {
        fn edit(&mut self, path: &str, change: impl FnOnce(&mut Row)) {
            self.version += 1;
            let row = self.rows.entry(path.to_owned()).or_default();
            let (old_keys, old_bytes) = row.charge();
            change(row);
            let (keys, bytes) = row.charge();
            self.keys = self.keys - old_keys + keys;
            self.bytes = self.bytes - old_bytes + bytes;
            if keys == 0
                && row.pins == 0
                && !row.claimed
                && !row.debt
                && !row.retiring
                && !row.damaged
            {
                self.rows.remove(path);
            }
        }

        fn paths(&self, prefixes: &[String]) -> Result<Vec<String>, ChanError> {
            if !self.complete {
                return Err(invalid("incomplete history inventory"));
            }
            let mut paths = prefixes.to_vec();
            paths.extend(
                self.rows
                    .keys()
                    .filter(|path| prefixes.iter().any(|p| under(path, p)))
                    .cloned(),
            );
            paths.sort();
            paths.dedup();
            Ok(paths)
        }

        fn victim(
            &self,
            fences: &Fences,
            pressure: Pressure,
            skipped: &BTreeSet<String>,
        ) -> Option<String> {
            self.rows
                .iter()
                .filter(|(path, row)| {
                    row.available()
                        && (pressure != Pressure::Bytes || row.tail_bytes > 0)
                        && !fences.covers(path)
                        && !skipped.contains(*path)
                })
                .min_by_key(|(path, row)| (row.last_attach, *path))
                .map(|(path, _)| path.clone())
        }
    }

    #[derive(Debug)]
    #[must_use]
    pub(crate) struct Pin {
        index: Index,
        path: String,
    }

    impl Drop for Pin {
        fn drop(&mut self) {
            self.index.lock().edit(&self.path, |row| row.pins -= 1);
        }
    }

    /// Component-prefix fences raised in the tenant's [`Fences`] under one
    /// owner, lowered when the claim drops.
    #[derive(Debug)]
    #[must_use]
    pub(crate) struct Claim {
        fences: Arc<Fences>,
        prefixes: Vec<String>,
        owner: FenceOwner,
    }

    impl Drop for Claim {
        fn drop(&mut self) {
            self.fences.lower(&self.prefixes);
        }
    }

    impl OwnedFences for Claim {
        fn owner(&self) -> FenceOwner {
            self.owner
        }
    }

    struct Victim {
        index: Index,
        path: String,
    }

    impl Drop for Victim {
        fn drop(&mut self) {
            self.index
                .lock()
                .edit(&self.path, |row| row.claimed = false);
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Pressure {
        Keys,
        Bytes,
        Gone,
        Retirement,
    }

    fn decoded_path(rel: &str) -> Option<String> {
        let mut parts = rel.strip_prefix("lineage/")?.split('/');
        let mut path = String::new();
        loop {
            let branch = parts.next()?;
            let part = parts.next()?;
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            match branch {
                "d" => {}
                "f" => {
                    let key = Key::new(&path).ok()?;
                    return (rel == key.record || rel == key.tail).then_some(path);
                }
                _ => return None,
            }
        }
    }

    fn cache_length(store: &SidecarStore, key: &Key) -> Result<Option<u64>, ChanError> {
        match store.read_strict(&key.tail, 0)? {
            StrictRead::Absent => Ok(None),
            StrictRead::Bytes(_) => Ok(Some(0)),
            StrictRead::OverBound { size } => Ok(Some(size)),
            StrictRead::NotRegular(_) => Err(invalid("cache is not a regular file")),
        }
    }

    fn cache_size(store: &SidecarStore, key: &Key) -> Result<u64, ChanError> {
        Ok(cache_length(store, key)?.unwrap_or(0))
    }

    /// Reserve recovery paths even if they have no lineage yet. Only the
    /// pair-free clean image can determine an eviction candidate's order.
    fn scan(
        workspace: &Workspace,
        rows: &mut BTreeMap<String, Row>,
        entries: &Entries,
    ) -> Result<(), ChanError> {
        let Some(store) = recovery::existing_store(workspace)? else {
            return Ok(());
        };
        let dir = format!("{RECOVERY_RECORDS}/documents");
        let records = store.list(&dir)?;
        let mut complete = records.unreadable.is_empty();
        for rel in records.records {
            if let Some(path) =
                recovery::recorded_path(&dir, &rel).or_else(|| recovery::journaled_path(&dir, &rel))
            {
                rows.entry(path).or_default().stored = true;
            } else {
                complete = false;
            }
        }
        let listing = store.list("lineage")?;
        complete &= listing.unreadable.is_empty();
        let mut histories = BTreeSet::new();
        for rel in listing.records {
            if rel.starts_with("lineage/bad/") {
                continue;
            }
            if let Some(path) = decoded_path(&rel) {
                histories.insert(path);
            } else {
                complete = false;
            }
        }
        for path in histories {
            let key = Key::new(&path)?;
            let row = rows.entry(path.clone()).or_default();
            let paired = row.stored;
            row.stored = true;
            if entries.get(&path, false).is_none() {
                match key.read(&store) {
                    Ok(Metadata::Images(images)) => {
                        if let Some(image) = images.iter().find(|image| image.owner.is_none()) {
                            row.last_attach = image.last_attach;
                        }
                        let selected = if paired {
                            match recovery::read(workspace, RecoveryKind::Document, &path)? {
                                Stored::Record(record)
                                    if matches!(
                                        record.lifecycle,
                                        RecoveryState::Dirty | RecoveryState::Conflicted { .. }
                                    ) =>
                                {
                                    Metadata::Images(images).select(Selector::Pair {
                                        journal: record.journal.as_deref(),
                                        version: record.authority.version,
                                    })
                                }
                                Stored::Unreadable(_) | Stored::Unusable(_) => None,
                                _ => Metadata::Images(images).select(Selector::Clean),
                            }
                        } else {
                            Metadata::Images(images).select(Selector::Clean)
                        };
                        if let Some(image) = selected {
                            row.last_attach = image.last_attach;
                            row.selected_epoch = Some(image.id);
                        }
                    }
                    Ok(Metadata::Missing) => {}
                    Ok(Metadata::Damaged) => row.damaged = true,
                    Err(error) => {
                        row.damaged = true;
                        complete = false;
                        tracing::warn!(path, %error, "could not inventory document history");
                    }
                }
            }
            match cache_size(&store, &key) {
                Ok(size) => row.tail_bytes = size,
                Err(error) => {
                    row.damaged = true;
                    complete = false;
                    tracing::warn!(path, %error, "could not inventory document cache");
                }
            }
        }
        if !complete {
            return Err(invalid("incomplete history inventory"));
        }
        Ok(())
    }

    impl Index {
        /// An index whose claims are raised in `fences`, the tenant gate's.
        pub(crate) fn fenced_by(fences: Arc<Fences>) -> Self {
            Self {
                state: Arc::default(),
                fences,
            }
        }

        fn lock(&self) -> MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        pub(in crate::path_gate) fn carried(
            &self,
            path: &str,
            epoch: Option<&str>,
        ) -> Option<moves::Carried> {
            self.fences.moves.carried(path, epoch)
        }

        pub(crate) fn version(&self) -> u64 {
            self.lock().version
        }

        pub(crate) fn selected_epoch(&self, path: &str) -> Result<Option<String>, Busy> {
            let state = self.lock();
            if state.scanning || !state.complete {
                return Err(Busy);
            }
            Ok(state
                .rows
                .get(path)
                .filter(|r| !r.retiring && !r.damaged && !r.claimed && r.recovery.is_none())
                .and_then(|r| r.selected_epoch.clone()))
        }

        pub(super) fn select_epoch(&self, path: &str, epoch: Option<&str>) {
            self.lock()
                .edit(path, |r| r.selected_epoch = epoch.map(str::to_owned));
        }

        /// Blocking, before recovery. A failed scan leaves growth disabled.
        pub(crate) fn inventory(&self, workspace: &Workspace) -> Result<(), ChanError> {
            if self.fences.filter.unreadable() {
                return Err(invalid("move inventory is unreadable"));
            }
            let (_, entries) = self.fences.filter.snapshot();
            self.inventory_filtered(workspace, &entries)
        }

        fn inventory_filtered(
            &self,
            workspace: &Workspace,
            entries: &Entries,
        ) -> Result<(), ChanError> {
            {
                let mut state = self.lock();
                if state.scanning
                    || !self.fences.is_empty()
                    || state
                        .rows
                        .values()
                        .any(|r| r.claimed || r.pending.is_some())
                {
                    return Err(invalid("history inventory is busy"));
                }
                state.complete = false;
                state.scanning = true;
                state.version += 1;
            }
            let mut rows = BTreeMap::new();
            let result = scan(workspace, &mut rows, entries);
            for ((source, target), bytes) in &entries.charges {
                // Only a move in progress can leave its history outside
                // both trees. Keep its charge under the logical source.
                let key = if rows.contains_key(target) && !rows.contains_key(source) {
                    target
                } else {
                    source
                };
                let row = rows.entry(key.clone()).or_default();
                row.tail_bytes = row.tail_bytes.max(*bytes);
            }
            let mut state = self.lock();
            for (path, old) in std::mem::take(&mut state.rows) {
                if old.pins > 0
                    || old.debt
                    || old.retiring
                    || rows.contains_key(&path)
                    || result.is_err()
                {
                    let row = rows.entry(path).or_default();
                    row.last_attach = row.last_attach.max(old.last_attach);
                    row.pins = old.pins;
                    row.debt = old.debt;
                    row.retiring = old.retiring;
                    if result.is_err() || old.retiring || old.debt {
                        row.stored |= old.stored;
                        row.tail_bytes = row.tail_bytes.max(old.tail_bytes);
                    }
                    if result.is_err() {
                        row.damaged |= old.damaged;
                    }
                }
            }
            for (path, row) in &mut rows {
                row.recovery = entries.get(path, false);
            }
            state.keys = rows.values().map(|row| row.charge().0).sum();
            state.bytes = rows.values().map(|row| u128::from(row.tail_bytes)).sum();
            state.rows = rows;
            state.scanning = false;
            state.complete = result.is_ok();
            state.version += 1;
            result
        }

        /// Acquire under the exact path guard. On contention drop that
        /// guard and retry outside all later locks.
        pub(crate) fn try_pin(&self, path: &str) -> Option<Pin> {
            let mut state = self.lock();
            if self.fences.covers(path)
                || state
                    .rows
                    .get(path)
                    .is_some_and(|row| row.claimed || row.recovery.is_some())
            {
                return None;
            }
            state.edit(path, |row| row.pins += 1);
            Some(Pin {
                index: self.clone(),
                path: path.to_owned(),
            })
        }

        #[cfg(test)]
        pub(crate) fn pinned(&self, path: &str) -> bool {
            self.lock().rows.get(path).is_some_and(|row| row.pins > 0)
        }

        /// How many pins hold `path`'s history ([`Self::try_pin`]): a
        /// session's own and each admission's that took one, 0 for a path
        /// with no row.
        #[cfg(test)]
        pub(crate) fn pin_count(&self, path: &str) -> usize {
            self.lock().rows.get(path).map_or(0, |row| row.pins)
        }

        pub(crate) fn touch(&self, path: &str, now: u64) {
            self.lock()
                .edit(path, |row| row.last_attach = row.last_attach.max(now));
        }

        pub(crate) fn last_attach(&self, path: &str) -> u64 {
            self.lock().rows.get(path).map_or(0, |row| row.last_attach)
        }

        #[cfg(all(test, unix))]
        pub(crate) fn charged_tail_bytes(&self, path: &str) -> u64 {
            self.lock().rows[path].tail_bytes
        }

        /// Hold cleanup or repair debt beyond the last session pin.
        pub(crate) fn protect(&self, path: &str, debt: bool) {
            // Dropping an unsettled slot can report a failure after the
            // invalidation already committed. Only retirement is owed then.
            self.lock()
                .edit(path, |row| row.debt = debt && !row.retiring);
        }

        /// A writer can bypass history only on positive evidence of absence.
        pub(crate) fn persisted(&self, path: &str) -> bool {
            let state = self.lock();
            !state.complete
                || state.rows.get(path).is_some_and(|row| {
                    row.stored
                        || row.pending.is_some()
                        || row.recovery.is_some()
                        || row.debt
                        || row.retiring
                        || row.damaged
                })
        }

        /// The committed publication still needs repair before another load.
        pub(crate) fn unsettled(&self, path: &str) -> bool {
            self.lock().rows.get(path).is_some_and(|row| row.debt)
        }

        pub(crate) fn damaged(&self, path: &str) -> bool {
            self.lock().rows.get(path).is_some_and(|row| row.damaged)
        }

        pub(crate) fn preserved(&self, path: &str) {
            self.lock().edit(path, |row| {
                row.damaged = false;
                row.selected_epoch = None;
            });
        }

        pub(super) fn cache_removed(&self, path: &str) {
            self.lock().edit(path, |row| row.tail_bytes = 0);
        }

        /// Check the current selector and cache under the claim, before
        /// a cold source can be moved or deleted.
        pub(crate) fn check_retirable(
            &self,
            store: &SidecarStore,
            path: &str,
        ) -> Result<(), ChanError> {
            if self.damaged(path) || self.retiring(path) {
                return Err(invalid("history is busy or unresolved"));
            }
            self.inspect(store, path, &Key::new(path)?)?;
            Ok(())
        }

        fn inspect(
            &self,
            store: &SidecarStore,
            path: &str,
            key: &Key,
        ) -> Result<Option<u64>, ChanError> {
            if matches!(key.read(store)?, Metadata::Damaged) {
                self.lock().edit(path, |row| {
                    // Recovery must be able to reach quarantine on load.
                    row.damaged = true;
                    row.retiring = false;
                });
                return Err(invalid("damaged history requires preservation"));
            }
            cache_length(store, key)
        }

        /// A cold load must finish this retirement before choosing an id.
        pub(crate) fn retiring(&self, path: &str) -> bool {
            self.lock().rows.get(path).is_some_and(|row| row.retiring)
        }

        /// Once the recovery pair is invalidated, any remaining repair
        /// must remove the selector and cache.
        pub(crate) fn retirement_owed(&self, path: &str) {
            self.lock().edit(path, |row| {
                row.debt = false;
                row.retiring = true;
            });
        }

        /// Under the pin or claim, after proving the recovery pair,
        /// selector and cache are all gone.
        pub(crate) fn forgotten(&self, path: &str) {
            self.lock().edit(path, |row| {
                row.stored = false;
                row.selected_epoch = None;
                row.tail_bytes = 0;
                row.last_attach = 0;
                row.debt = false;
                row.retiring = false;
                row.damaged = false;
            });
        }

        pub(crate) fn paths(&self, prefixes: &[String]) -> Result<Vec<String>, ChanError> {
            let filter = &self.fences.filter;
            let version = filter
                .check_prefixes(prefixes)
                .map_err(|_| invalid("history is covered by a move"))?;
            let paths = self.lock().paths(prefixes)?;
            filter
                .confirm(version, paths)
                .map_err(|_| invalid("move coverage changed"))
        }

        /// The caller holds the planned exact guards. Existing session pins
        /// remain valid, but no new admission can enter a claimed subtree.
        /// The fences are raised in the tenant's [`Fences`], so the gate
        /// refuses every covered admission, with or without a row.
        pub(crate) fn try_claim(
            &self,
            prefixes: &[String],
            planned: &[String],
        ) -> Result<Option<Claim>, ChanError> {
            let filter = &self.fences.filter;
            let Ok(version) = filter.check_prefixes(prefixes) else {
                return Ok(None);
            };
            let state = self.lock();
            if state.paths(prefixes)? != planned
                || planned.iter().any(|p| {
                    state.rows.get(p).is_some_and(|row| {
                        row.claimed || row.recovery.is_some() || row.pending.is_some()
                    })
                })
            {
                return Ok(None);
            }
            let Some(owner) = self.fences.try_raise(prefixes) else {
                return Ok(None);
            };
            let claim = Claim {
                fences: Arc::clone(&self.fences),
                prefixes: prefixes.to_vec(),
                owner,
            };
            drop(state);
            Ok(filter.confirm(version, claim).ok())
        }

        /// The slot owns this path. Claim victims one at a time without
        /// acquiring their path or session locks. The reservation charges
        /// only growth, including jobs whose writes have yet to begin.
        pub(crate) fn reserve(
            &self,
            store: &SidecarStore,
            path: &str,
            tail_bytes: usize,
        ) -> Result<Reservation, ChanError> {
            let requested =
                u64::try_from(tail_bytes).map_err(|_| invalid("cache size overflow"))?;
            let mut skipped = BTreeSet::from([path.to_owned()]);
            loop {
                let (victim, pressure) = {
                    let mut state = self.lock();
                    let old = state.rows.get(path);
                    if state.scanning
                        || old.is_some_and(|row| {
                            row.claimed
                                || row.recovery.is_some()
                                || row.retiring
                                || row.pending.is_some()
                        })
                        || (self.fences.covers(path) && old.is_none_or(|row| row.pins == 0))
                    {
                        return Err(invalid("history is busy"));
                    }
                    let new = !old.is_some_and(|row| row.stored);
                    if new && !state.complete {
                        return Err(invalid("incomplete history inventory"));
                    }
                    let extra = requested.saturating_sub(old.map_or(0, |row| row.tail_bytes));
                    let pressure = if new && state.keys >= KEY_LIMIT {
                        Some(Pressure::Keys)
                    } else if extra > 0
                        && (!state.complete || state.bytes + u128::from(extra) > BYTE_LIMIT)
                    {
                        Some(Pressure::Bytes)
                    } else {
                        None
                    };
                    let candidate = pressure.filter(|_| state.complete).and_then(|reason| {
                        state
                            .victim(&self.fences, reason, &skipped)
                            .map(|p| (p, reason))
                    });
                    if let Some((target, reason)) = candidate {
                        state.edit(&target, |row| row.claimed = true);
                        (
                            Victim {
                                index: self.clone(),
                                path: target,
                            },
                            reason,
                        )
                    } else {
                        if pressure == Some(Pressure::Keys) {
                            return Err(invalid("document history capacity exhausted"));
                        }
                        let bytes = if pressure.is_none() { requested } else { 0 };
                        state.edit(path, |row| row.pending = Some(bytes));
                        return Ok(Reservation {
                            index: self.clone(),
                            path: path.to_owned(),
                            bytes,
                        });
                    }
                };
                skipped.insert(victim.path.clone());
                if let Err(error) = victim.remove(store, pressure) {
                    tracing::warn!(path = victim.path, %error, "could not evict document history");
                }
            }
        }

        /// Called only after normal recovery, before serving. A missing
        /// stat alone cannot distinguish absence from losing a mount.
        pub(crate) fn sweep(&self, workspace: &Workspace, gone: GoneFiles) {
            if gone != GoneFiles::Draft {
                return;
            }
            let paths: Vec<_> = {
                let state = self.lock();
                if !state.complete {
                    return;
                }
                state
                    .rows
                    .iter()
                    .filter(|(_, row)| row.available())
                    .map(|(p, _)| p.clone())
                    .collect()
            };
            for path in paths {
                let victim = {
                    let mut state = self.lock();
                    if !state.complete
                        || self.fences.covers(&path)
                        || !state.rows.get(&path).is_some_and(Row::available)
                    {
                        continue;
                    }
                    state.edit(&path, |row| row.claimed = true);
                    Victim {
                        index: self.clone(),
                        path,
                    }
                };
                if !matches!(
                    workspace.classify_workspace_path(&victim.path),
                    Ok(WorkspacePath::Missing)
                ) || !matches!(workspace.look(&victim.path), Look::Absent(_))
                {
                    continue;
                }
                let removed = workspace
                    .editor_sessions()
                    .and_then(|store| victim.remove(store, Pressure::Gone));
                if let Err(error) = removed {
                    tracing::warn!(path = victim.path, %error, "could not sweep document history");
                }
            }
        }

        /// The caller has proved deletion and holds the exact guard and
        /// slot, or the checked prefix claim. Its own session may be pinned.
        pub(crate) fn retire(&self, store: &SidecarStore, path: &str) -> Result<(), ChanError> {
            {
                let mut state = self.lock();
                if state.scanning
                    || state.rows.get(path).is_some_and(|r| {
                        r.claimed
                            || r.recovery.is_some()
                            || r.pending.is_some()
                            || r.debt
                            || r.damaged
                    })
                {
                    return Err(invalid("history is busy or unresolved"));
                }
                state.edit(path, |row| row.claimed = true);
            }
            let victim = Victim {
                index: self.clone(),
                path: path.to_owned(),
            };
            if !victim.remove(store, Pressure::Retirement)? {
                return Err(invalid("history still has a recovery pair"));
            }
            Ok(())
        }
    }

    impl Victim {
        fn remove(&self, store: &SidecarStore, pressure: Pressure) -> Result<bool, ChanError> {
            let path = &self.path;
            let key = Key::new(path)?;
            if !recovery::pair_absent(store, path)? {
                return Ok(false);
            }
            let size = self.index.inspect(store, path, &key)?;
            if matches!(pressure, Pressure::Gone | Pressure::Retirement) {
                self.index.retirement_owed(path);
            }
            if pressure == Pressure::Bytes && size == Some(0) {
                self.index.cache_removed(path);
                return Ok(false);
            }
            // An absent cache can still be charged after an uncertain
            // unlink. Prove the removal by syncing its directory again.
            let bytes = size.unwrap_or_else(|| self.index.lock().rows[path].tail_bytes);
            store.remove_reported(&key.tail).into_result()?;
            self.index.cache_removed(path);
            if pressure != Pressure::Bytes {
                let removed = store.remove_reported(&key.record);
                if matches!(removed, Outcome::Unknown(_)) {
                    self.index.retirement_owed(path);
                }
                if let Err(error) = removed.into_result() {
                    if bytes != 0 {
                        tracing::info!(path, reason = ?pressure, count = 1, bytes, "removed document cache only");
                    }
                    return Err(error);
                }
                self.index.forgotten(path);
            }
            tracing::info!(path, reason = ?pressure, count = 1, bytes, "removed document history data");
            Ok(true)
        }
    }

    /// Keep this guard through the final store operation. Report the image
    /// outcome even when the following recovery switch fails. Report cache
    /// removal or replacement only after a successful selector switch.
    #[derive(Debug)]
    #[must_use]
    pub(crate) struct Reservation {
        index: Index,
        path: String,
        bytes: u64,
    }

    impl Reservation {
        pub(crate) fn keep_tail(&self) -> bool {
            self.bytes != 0
        }

        pub(crate) fn record(&mut self, outcome: &Outcome<()>, last_attach: u64) {
            self.index.lock().edit(&self.path, |row| match outcome {
                Outcome::Done(()) => {
                    row.stored = true;
                    row.damaged = false;
                    row.last_attach = row.last_attach.max(last_attach);
                }
                Outcome::Unknown(_) => {
                    row.stored = true;
                    row.selected_epoch = None;
                    row.debt = true;
                }
                Outcome::NotDone(_) => {}
            });
        }

        pub(crate) fn cache(&mut self, outcome: &Outcome<()>) {
            self.index.lock().edit(&self.path, |row| match outcome {
                Outcome::Done(()) => row.tail_bytes = self.bytes,
                Outcome::Unknown(_) => row.tail_bytes = row.tail_bytes.max(self.bytes),
                Outcome::NotDone(_) => {}
            });
        }

        pub(crate) fn recheck_tail(&mut self, store: &SidecarStore) -> Result<(), ChanError> {
            let key = Key::new(&self.path)?;
            let bytes = if self.bytes == 0 {
                // A failed removal can leave the name absent in memory
                // before the directory entry is durably gone.
                store.remove_reported(&key.tail).into_result()?;
                0
            } else {
                cache_size(store, &key)?
            };
            self.index
                .lock()
                .edit(&self.path, |row| row.tail_bytes = bytes);
            Ok(())
        }
    }

    impl Drop for Reservation {
        fn drop(&mut self) {
            self.index.lock().edit(&self.path, |row| row.pending = None);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::{
            sha256_hex, text_hash, ChangeSetJson, Checkpoint, History, Image, LoggedUpdate,
            Selector, Tail, UpdateJson,
        };
        use super::*;
        use crate::path_gate::doc_sessions::changes::Section;
        use chan_workspace::sidecar_store::stages::{self, Stage};
        use chan_workspace::{AtomicWriteKind, Library};
        use tempfile::TempDir;

        fn fixture() -> (TempDir, TempDir, Arc<Workspace>, Index) {
            let config = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let library = Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let ws = library.open_workspace(root.path()).unwrap();
            let index = Index::default();
            index.inventory(&ws).unwrap();
            (config, root, ws, index)
        }

        fn history(store: &SidecarStore, path: &str, seen: u64, bytes: &[u8]) -> Key {
            let key = Key::new(path).unwrap();
            let mut image = Image::new(1, Some(Checkpoint::new(Some(1), Some(1), b"file")));
            image.last_attach = seen;
            key.publish(store, None, Some(&image))
                .into_result()
                .unwrap();
            if !bytes.is_empty() {
                store.replace_cache(&key.tail, bytes).into_result().unwrap();
            }
            key
        }

        fn numbered() -> History {
            let mut image = Image::new(0, None);
            image.advance(1, Some(("sender", 1, 1)), 11, None).unwrap();
            image.checkpoint = Some(Checkpoint::new(Some(1), Some(10), b"file"));
            let mut tail = Tail::new(0, "file");
            let update = UpdateJson {
                client_id: "sender".into(),
                changes: ChangeSetJson {
                    sections: vec![Section::Retain(4)],
                },
            };
            tail.push(Arc::new(LoggedUpdate::new(
                update,
                Some(1),
                text_hash("file"),
            )));
            History { image, tail }
        }

        #[test]
        fn cache_requires_checked_contiguous_utf16_spans_through_the_head() {
            use super::super::MAX_VERSION;

            let (_config, _root, ws, _index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let key = Key::new("a.md").unwrap();
            let text = "\u{1f334}\nx";
            let load = |sections: Vec<Section>, retained: u64| {
                let mut tail = Tail::new(0, "start");
                for (n, sections) in [sections, vec![Section::Retain(retained)]]
                    .into_iter()
                    .enumerate()
                {
                    let update = UpdateJson {
                        client_id: "a".into(),
                        changes: ChangeSetJson { sections },
                    };
                    let hash = if n == 1 { text_hash(text) } else { None };
                    tail.push(Arc::new(LoggedUpdate::new(update, None, hash)));
                }
                let mut image =
                    Image::new(2, Some(Checkpoint::new(Some(2), None, text.as_bytes())));
                let bytes = tail.encode(&image.id).unwrap();
                image.tail_sha256 = Some(sha256_hex(&bytes));
                assert!(image.valid());
                key.publish(store, None, Some(&image))
                    .into_result()
                    .unwrap();
                store
                    .replace_cache(&key.tail, &bytes)
                    .into_result()
                    .unwrap();
                key.load_tail(store, &image, text)
            };
            let edit = |del| Section::Edit {
                del,
                lines: vec!["\u{1f334}".into(), "x".into()],
            };
            assert_eq!(load(vec![edit(5)], 4).base, 0);
            let gap = Tail::new(2, text);
            assert_eq!(load(vec![Section::Retain(3)], 4), gap);
            assert_eq!(load(vec![Section::Retain(3)], 3), gap);
            assert_eq!(load(vec![edit(MAX_VERSION + 1)], 4), gap);
            assert_eq!(
                load(
                    vec![
                        edit(u64::MAX),
                        Section::Edit {
                            del: 1,
                            lines: vec![]
                        }
                    ],
                    4
                ),
                gap
            );
        }

        #[test]
        fn history_refuses_invalid_paths_before_probing_an_absent_store() {
            let (_config, _root, ws, index) = fixture();
            assert!(matches!(
                History::read(&ws, &index, "../a", Selector::Clean, ""),
                Err(ChanError::PathEscape)
            ));
            assert!(matches!(
                History::retire_pair(&ws, &index, "../a", || Outcome::Done(())),
                Outcome::NotDone(ChanError::PathEscape)
            ));
            assert!(!ws.paths().editor_sessions.try_exists().unwrap());
        }

        #[test]
        fn malformed_format_is_preservable_but_a_newer_integer_format_refuses() {
            let (_config, _root, ws, _index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let key = Key::new("a.md").unwrap();
            for format in ["2", "null", r#""oops""#, "0", "-1", "1.5"] {
                let bytes = format!(r#"{{"format":{format}}}"#);
                store
                    .publish_record(&key.record, AtomicWriteKind::Bytes, |sink| {
                        sink.write_chunk(bytes.as_bytes())
                    })
                    .into_result()
                    .unwrap();
                let read = key.read(store);
                if format == "2" {
                    assert!(read.is_err());
                } else {
                    assert!(matches!(read, Ok(Metadata::Damaged)), "{format}: {read:?}");
                }
            }
        }

        #[test]
        fn deep_unicode_history_reopens_with_receipt_cache_and_attach_order() {
            let (config, root, ws, index) = fixture();
            let parent = format!("{}\u{96ea}", "a".repeat(157));
            let leaf = format!("{}.md", "b".repeat(195));
            let path = format!("{}{leaf}", format!("{parent}/").repeat(24));
            let folder = format!("lineage/{}f/{leaf}", format!("d/{parent}/").repeat(24));
            assert!(path.len() < 4096 && folder.len() > 4096);
            let mut expected = numbered();
            let cache = expected.tail.encode(&expected.image.id).unwrap();
            let pin = index.try_pin(&path).unwrap();
            assert!(!index.persisted(&path));
            index.touch(&path, 47);
            expected
                .clean(&ws, &index, &path, || Outcome::Done(()))
                .into_result()
                .unwrap();
            drop(pin);
            assert_eq!(totals(&index), (1, cache.len() as u128));
            drop(index);
            drop(ws);

            let library = Library::open_at(config.path().join("config.toml")).unwrap();
            let ws = library.open_workspace(root.path()).unwrap();
            let index = Index::default();
            index.inventory(&ws).unwrap();
            assert!(index.persisted(&path));
            assert_eq!(index.last_attach(&path), 47);
            assert_eq!(totals(&index), (1, cache.len() as u128));
            let store = recovery::existing_store(&ws).unwrap().unwrap();
            let mut files = store.list("lineage").unwrap().records;
            files.sort();
            assert_eq!(
                files,
                [format!("{folder}/record"), format!("{folder}/tail")]
            );
            let _pin = index.try_pin(&path).unwrap();
            let loaded = History::read(&ws, &index, &path, Selector::Clean, "file")
                .unwrap()
                .unwrap();
            expected.image.last_attach = 47;
            expected.image.tail_sha256 = Some(sha256_hex(&cache));
            assert_eq!(loaded.image, expected.image);
            assert_eq!(loaded.tail, expected.tail);
        }

        #[cfg(unix)]
        #[test]
        fn links_and_nonregular_selectors_refuse_load_switch_and_retirement() {
            use std::os::unix::fs::symlink;

            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let original = numbered();
            original
                .clean(&ws, &index, "real/keep.md", || Outcome::Done(()))
                .into_result()
                .unwrap();
            let dir = store.root().join("lineage/d");
            symlink("real", dir.join("alias")).unwrap();
            std::fs::create_dir(dir.join("real/f/link.md")).unwrap();
            symlink("../keep.md/record", dir.join("real/f/link.md/record")).unwrap();
            std::fs::create_dir_all(dir.join("real/f/special.md/record")).unwrap();
            for path in ["alias/keep.md", "real/link.md", "real/special.md"] {
                let _pin = index.try_pin(path).unwrap();
                assert!(History::read(&ws, &index, path, Selector::Clean, "file").is_err());
                assert!(matches!(
                    numbered().clean(&ws, &index, path, || panic!("selector switched")),
                    Outcome::NotDone(_)
                ));
                assert!(index.retire(store, path).is_err());
            }
            assert!(dir.join("alias").is_symlink());
            assert!(dir.join("real/f/link.md/record").is_symlink());
            assert!(dir.join("real/f/special.md/record").is_dir());
            // Even an exact digest match cannot authorize following a link.
            let selected = Key::new("real/keep.md")
                .unwrap()
                .read(store)
                .unwrap()
                .select(Selector::Clean)
                .unwrap();
            let duplicate = Key::new("real/duplicate.md").unwrap();
            duplicate
                .publish(store, None, Some(&selected))
                .into_result()
                .unwrap();
            symlink("../keep.md/tail", store.root().join(&duplicate.tail)).unwrap();
            assert_eq!(
                duplicate.load_tail(store, &selected, "file"),
                Tail::new(1, "file")
            );
            assert!(matches!(
                store.replace_cache(&duplicate.tail, b"replacement"),
                Outcome::NotDone(_)
            ));
            assert!(index.retire(store, "real/duplicate.md").is_err());
            assert!(store.root().join(&duplicate.tail).is_symlink());
            let loaded = History::read(&ws, &index, "real/keep.md", Selector::Clean, "file")
                .unwrap()
                .unwrap();
            assert_eq!(loaded.image.id, original.image.id);
            assert_eq!(loaded.tail, original.tail);
        }

        #[test]
        fn oversized_selector_and_overlong_component_leave_existing_history_intact() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let original = numbered();
            original
                .clean(&ws, &index, "real/keep.md", || Outcome::Done(()))
                .into_result()
                .unwrap();
            let bad = Key::new("real/bad.md").unwrap();
            let bytes = vec![b'x'; 512 * 1024 + 1];
            store
                .publish_record(&bad.record, AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(&bytes)
                })
                .into_result()
                .unwrap();
            let too_long = format!("real/{}", "a".repeat(256));
            for path in ["real/bad.md", &too_long] {
                assert!(History::read(&ws, &index, path, Selector::Clean, "file").is_err());
                assert!(matches!(
                    numbered().clean(&ws, &index, path, || panic!("selector switched")),
                    Outcome::NotDone(_)
                ));
            }
            assert_eq!(
                store.read_strict(&bad.record, bytes.len() as u64).unwrap(),
                StrictRead::Bytes(bytes)
            );
            assert!(store.list("lineage/bad").unwrap().records.is_empty());
            let loaded = History::read(&ws, &index, "real/keep.md", Selector::Clean, "file")
                .unwrap()
                .unwrap();
            assert_eq!(loaded.image.id, original.image.id);
            assert_eq!(loaded.tail, original.tail);
        }

        fn write(store: &SidecarStore, rel: &str) {
            store
                .publish_record(rel, AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"foreign")
                })
                .into_result()
                .unwrap();
        }

        fn totals(index: &Index) -> (usize, u128) {
            let state = index.lock();
            (state.keys, state.bytes)
        }

        // Fill the remaining capacity with protected rows. The real store
        // contains every candidate and the incoming key is reserved normally.
        fn fill(index: &Index, keys: usize, bytes: u128) {
            let mut state = index.lock();
            let mut left = bytes - state.bytes;
            for i in state.keys..keys {
                let size = left.min(256 * 1024);
                state.edit(&format!("busy/{i}"), |row| {
                    row.stored = true;
                    row.debt = true;
                    row.tail_bytes = u64::try_from(size).unwrap();
                });
                left -= size;
            }
            assert_eq!((state.keys, state.bytes), (keys, bytes));
        }

        #[test]
        fn a_filtered_inventory_keeps_charges_and_selects_only_cold_uncovered_epochs() {
            let (_config, _root, workspace, index) = fixture();
            let store = workspace.editor_sessions().unwrap();
            let path = "covered/item";
            let key = history(store, path, 12, b"abc");
            let expected = key.read(store).unwrap().select(Selector::Clean).unwrap().id;
            let version = index.version();
            index.inventory(&workspace).unwrap();
            assert_ne!(index.version(), version);
            assert_eq!(index.selected_epoch(path), Ok(Some(expected.clone())));
            assert_eq!(index.selected_epoch("covered/ITEM"), Ok(None));

            let held = Coverage::Held("recovery".into());
            let entries = vec![
                ("covered".into(), held.clone()),
                ("private/x".into(), held.clone()),
            ];
            assert!(index.fences.filter.replace(0, entries, None));
            index.inventory(&workspace).unwrap();
            assert_eq!(index.selected_epoch(path), Ok(None));
            assert_eq!(index.lock().rows[path].recovery, Some(held));
            assert_eq!(totals(&index), (1, 3));
            assert!(index.try_pin(path).is_none());
            assert!(index.reserve(store, path, 0).is_err());
            let prefixes = vec![String::from("private")];
            assert!(index.paths(&prefixes).is_err());
            assert!(index.try_claim(&prefixes, &prefixes).unwrap().is_none());
            fill(&index, KEY_LIMIT, 3);
            assert!(index.reserve(store, "other", 0).is_err());
            assert_eq!(index.lock().rows[path].tail_bytes, 3);
            assert!(index.fences.filter.replace(0, Vec::new(), None));
            index.inventory(&workspace).unwrap();
            assert_eq!(index.selected_epoch(path), Ok(Some(expected)));
            assert!(index.try_pin(path).is_some());
        }

        #[test]
        fn only_a_committed_selector_switch_affirms_a_new_epoch() {
            let (_config, _root, workspace, index) = fixture();
            let image = numbered();
            let path = "a";
            image
                .clean(&workspace, &index, path, || Outcome::Done(()))
                .into_result()
                .unwrap();
            assert_eq!(index.selected_epoch(path), Ok(Some(image.image.id)));
            let changed = numbered();
            let result = changed.clean(&workspace, &index, path, || {
                Outcome::Unknown(invalid("unproved"))
            });
            assert!(matches!(result, Outcome::Unknown(_)));
            assert_eq!(index.selected_epoch(path), Ok(None));
            index.lock().scanning = true;
            assert_eq!(index.selected_epoch(path), Err(Busy));
        }

        #[test]
        fn inventory_probes_without_creating_and_refuses_growth_after_partial_listing() {
            let (_config, _root, ws, index) = fixture();
            index.sweep(&ws, GoneFiles::Draft);
            assert!(!ws.paths().editor_sessions.try_exists().unwrap());
            let store = ws.editor_sessions().unwrap();
            let key = history(store, "notes/n.md", 27, b"abc");
            history(store, "other.md", 19, b"xy");
            write(store, "v1/documents/notes/n.md.json");
            write(store, "v1/documents/notes/n.md.journal");
            write(store, "v1/documents/lone.md.journal");
            write(store, "lineage/bad/set/record");
            index.inventory(&ws).unwrap();
            assert_eq!(totals(&index), (3, 5));
            assert_eq!(index.last_attach("notes/n.md"), 27);
            assert_eq!(decoded_path(&key.record).as_deref(), Some("notes/n.md"));
            assert_eq!(decoded_path(&key.tail).as_deref(), Some("notes/n.md"));
            assert!(decoded_path("lineage/d/name/record").is_none());

            let fault =
                chan_workspace::list_entry_faults::fail_entries_of(&store.root().join("lineage/d"));
            assert!(index.inventory(&ws).is_err());
            assert!(index.persisted("new.md"));
            assert!(index.paths(&["notes".into()]).is_err());
            assert!(index.reserve(store, "new.md", 0).is_err());
            let replacement = index.reserve(store, "other.md", 3).unwrap();
            assert!(!replacement.keep_tail());
            drop(replacement);
            index.sweep(&ws, GoneFiles::Draft);
            drop(fault);
            index.inventory(&ws).unwrap();
            assert_eq!(totals(&index), (3, 5));
            assert!(index.reserve(store, "new.md", 1).unwrap().keep_tail());
            assert!(!index.persisted("new.md"));
        }

        #[test]
        fn inventory_refuses_unknown_files_in_the_recovery_directory() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            write(store, "v1/documents/stray");
            assert!(index.inventory(&ws).is_err());
            assert!(index.reserve(store, "a.md", 0).is_err());
        }

        #[test]
        fn post_inventory_damage_can_be_preserved_after_refused_retirement() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let key = history(store, "a.md", 1, b"cache");
            index.inventory(&ws).unwrap();
            write(store, &key.record);
            assert!(index.retire(store, "a.md").is_err());
            assert!(!index.retiring("a.md"));
            assert_eq!(totals(&index), (1, 5));
            assert!(History::read(&ws, &index, "a.md", Selector::Clean, "file")
                .unwrap()
                .is_none());
            assert_eq!(store.list("lineage/bad").unwrap().records.len(), 1);
            assert!(!index.persisted("a.md"));
        }

        #[test]
        fn quarantine_clears_damage_even_when_cache_cleanup_fails() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let key = history(store, "a.md", 1, b"cache");
            write(store, &key.record);
            index.inventory(&ws).unwrap();
            let root = store.root().to_path_buf();
            let fault = stages::observe(move |at, rel, stage| {
                if at == root && rel == key.tail && stage == Stage::Unlink {
                    return Err(std::io::Error::other("cannot unlink cache"));
                }
                Ok(())
            });
            assert!(History::read(&ws, &index, "a.md", Selector::Clean, "file")
                .unwrap()
                .is_none());
            drop(fault);
            assert_eq!(totals(&index), (1, 5));
            assert!(!index.lock().rows["a.md"].damaged);
            index.retire(store, "a.md").unwrap();
            assert_eq!(totals(&index), (0, 0));
        }

        /// The index's coverage is the tenant gate's fences, whoever raised
        /// them: a fence refuses a pin under it and a new inventory, and a
        /// claim through the index is raised in those fences until it drops.
        #[test]
        fn the_gates_fences_cover_the_index() {
            let (_config, _root, ws, _) = fixture();
            let fences = Arc::new(Fences::default());
            let index = Index::fenced_by(Arc::clone(&fences));
            let notes = ["notes".to_owned()];
            assert!(fences.try_raise(&notes).is_some());
            assert!(index.try_pin("notes/a.md").is_none(), "a fenced path");
            assert!(index.try_pin("notespill/a.md").is_some(), "a sibling");
            assert!(index.inventory(&ws).is_err(), "no inventory under a fence");
            fences.lower(&notes);
            index.inventory(&ws).unwrap();
            assert!(index.try_pin("notes/a.md").is_some());

            let to = ["to".to_owned()];
            let claim = index
                .try_claim(&to, &index.paths(&to).unwrap())
                .unwrap()
                .expect("a free prefix is claimed");
            assert!(fences.covers("to/b.md"), "the claim is a fence of the gate");
            assert!(fences.try_raise(&["to/b".to_owned()]).is_none());
            drop(claim);
            assert!(!fences.covers("to/b.md"), "and goes with the claim");
        }

        /// A claim's fences are its owner's: another claim's owner meets
        /// them as another's, and the claim's own owner does not.
        #[test]
        fn a_claims_fences_are_its_owners() {
            let (_config, _root, ws, _) = fixture();
            let fences = Arc::new(Fences::default());
            let index = Index::fenced_by(Arc::clone(&fences));
            index.inventory(&ws).unwrap();
            let claim = |prefix: &str| {
                let prefixes = [prefix.to_owned()];
                index
                    .try_claim(&prefixes, &index.paths(&prefixes).unwrap())
                    .unwrap()
                    .expect("a free prefix is claimed")
            };
            let (notes, to) = (claim("notes"), claim("to"));
            assert_eq!(
                (
                    fences.covered_by_another("notes/a.md", notes.owner()),
                    fences.covered_by_another("notes/a.md", to.owner()),
                    fences.covered_by_another("to/b.md", to.owner()),
                    fences.covered_by_another("to/b.md", notes.owner()),
                ),
                (false, true, false, true),
                "(notes/a.md another's to its claim's owner, to the other claim's; to/b.md \
                 another's to its claim's owner, to the other claim's)"
            );
        }

        #[test]
        fn prefix_claim_rechecks_the_exact_plan_and_blocks_only_its_subtrees() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            history(store, "notes/from.md", 2, b"x");
            history(store, "notespill/a.md", 1, b"y");
            index.inventory(&ws).unwrap();
            let prefixes = ["to".to_owned(), "notes".into(), "to".into()];
            let planned = index.paths(&prefixes).unwrap();
            assert_eq!(planned, ["notes", "notes/from.md", "to"]);
            let current = index.try_pin("to/new.md").unwrap();
            assert!(index.try_claim(&prefixes, &planned).unwrap().is_none());
            let planned = index.paths(&prefixes).unwrap();
            let claim = index.try_claim(&prefixes, &planned).unwrap().unwrap();
            assert!(index.try_pin("notes/from.md").is_none());
            assert!(index.try_pin("to/another.md").is_none());
            assert!(index.try_pin("notespill/a.md").is_some());
            let nested = ["notes/private".to_owned()];
            assert!(index.try_claim(&nested, &nested).unwrap().is_none());
            let above = [String::new()];
            assert!(index
                .try_claim(&above, &index.paths(&above).unwrap())
                .unwrap()
                .is_none());
            drop(current);
            assert!(index.try_pin("to/new.md").is_none());
            drop(claim);
            let first = index.try_pin("to/new.md").unwrap();
            let second = index.try_pin("to/new.md").unwrap();
            drop(first);
            assert!(index.pinned("to/new.md"));
            drop(second);
            assert!(!index.pinned("to/new.md"));
        }

        #[test]
        fn reservations_charge_replacement_growth_once_until_the_result_is_proved() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            history(store, "held.md", 4, b"abcd");
            index.inventory(&ws).unwrap();
            fill(&index, 9999, 128 * 1024 * 1024 - 2);
            let mut growing = index.reserve(store, "held.md", 6).unwrap();
            assert!(growing.keep_tail());
            assert_eq!(totals(&index), (10000 - 1, 128 * 1024 * 1024));
            assert!(index.reserve(store, "held.md", 5).is_err());
            let extra = index.reserve(store, "extra.md", 1).unwrap();
            assert!(!extra.keep_tail());
            assert!(index.persisted("extra.md"));
            assert_eq!(totals(&index), (10000, 128 * 1024 * 1024));
            assert!(index.reserve(store, "overflow.md", 0).is_err());
            drop(extra);
            assert!(!index.persisted("extra.md"));
            growing.record(&Outcome::Done(()), 7);
            growing.cache(&Outcome::Unknown(invalid("ambiguous rename")));
            drop(growing);
            assert_eq!(totals(&index), (9999, 128 * 1024 * 1024));
            let mut shrinking = index.reserve(store, "held.md", 1).unwrap();
            shrinking.cache(&Outcome::Unknown(invalid("ambiguous shrink")));
            assert_eq!(totals(&index), (9999, 128 * 1024 * 1024));
            shrinking.recheck_tail(store).unwrap();
            drop(shrinking);
            assert_eq!(totals(&index), (9999, 128 * 1024 * 1024 - 2));
            assert_eq!(index.last_attach("held.md"), 7);
            let mut failed = index.reserve(store, "extra.md", 1).unwrap();
            failed.record(&Outcome::NotDone(invalid("refused")), 9);
            drop(failed);
            assert_eq!(totals(&index), (9999, 128 * 1024 * 1024 - 2));
            let mut uncertain = index.reserve(store, "extra.md", 1).unwrap();
            uncertain.record(&Outcome::Unknown(invalid("issued")), 9);
            drop(uncertain);
            assert_eq!(totals(&index), (10000, 128 * 1024 * 1024 - 2));
            assert!(index.unsettled("extra.md"));
            assert!(index.reserve(store, "extra.md", 0).is_ok());
        }

        #[test]
        fn overfull_inventory_evicts_keys_then_only_the_remaining_excess_bytes() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let first = history(store, "first.md", 1, b"");
            let second = history(store, "second.md", 2, b"2");
            let third = history(store, "third.md", 3, b"333");
            let last = history(store, "last.md", 4, b"4");
            index.inventory(&ws).unwrap();
            fill(&index, 10_001, 128 * 1024 * 1024 + 2);
            let pending = index.reserve(store, "next.md", 2).unwrap();
            assert!(pending.keep_tail());
            assert_eq!(totals(&index), (10_000, 128 * 1024 * 1024));
            for key in [first, second] {
                assert!(matches!(key.read(store).unwrap(), Metadata::Missing));
                assert_eq!(cache_size(store, &key).unwrap(), 0);
            }
            assert!(matches!(third.read(store).unwrap(), Metadata::Images(_)));
            assert_eq!(cache_size(store, &third).unwrap(), 0);
            assert_eq!(cache_size(store, &last).unwrap(), 1);
        }

        #[test]
        fn no_victim_omits_the_cache_then_refuses_first_publication() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            fill(&index, 9_999, 128 * 1024 * 1024);
            let first = numbered();
            let _pin = index.try_pin("first.md").unwrap();
            first
                .clean(&ws, &index, "first.md", || Outcome::Done(()))
                .into_result()
                .unwrap();
            let loaded = History::read(&ws, &index, "first.md", Selector::Clean, "file")
                .unwrap()
                .unwrap();
            assert_eq!(loaded.image, first.image);
            assert_eq!(loaded.tail, Tail::new(1, "file"));
            let _next = index.try_pin("next.md").unwrap();
            assert!(matches!(
                numbered().clean(&ws, &index, "next.md", || panic!("selector switched")),
                Outcome::NotDone(_)
            ));
            assert_eq!(totals(&index), (10_000, 128 * 1024 * 1024));
            assert_eq!(
                store.list("lineage").unwrap().records,
                ["lineage/f/first.md/record"]
            );
        }

        #[derive(Default)]
        struct Fields(BTreeMap<String, String>);

        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_owned(), format!("{value:?}"));
            }
        }

        struct Capture(Arc<Mutex<Vec<Fields>>>);

        impl tracing::Subscriber for Capture {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut fields = Fields::default();
                event.record(&mut fields);
                if fields.0.contains_key("reason") {
                    self.0.lock().unwrap().push(fields);
                }
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        fn logged(reason: &str, bytes: u64, work: impl FnOnce()) {
            let log = Arc::new(Mutex::new(Vec::new()));
            // Prevent a parallel test's first visit caching this callsite as disabled.
            let _registered = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            tracing::subscriber::with_default(Capture(Arc::clone(&log)), || {
                tracing::callsite::rebuild_interest_cache();
                work();
            });
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 1);
            let fields = &log[0].0;
            assert_eq!(fields["reason"], reason);
            assert_eq!(fields["count"], "1");
            assert_eq!(fields["bytes"], bytes.to_string());
            assert!(!fields.contains_key("text"));
        }

        #[test]
        fn key_pressure_rechecks_foreign_journals_and_claims_until_both_removals_finish() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            history(store, "foreign.md", 0, b"fo");
            history(store, "pinned.md", 0, b"pin");
            history(store, "live.md", 1, b"ram");
            let a = history(store, "a.md", 4, b"four");
            let b = history(store, "b.md", 4, b"b");
            index.inventory(&ws).unwrap();
            write(store, "v1/documents/foreign.md.journal");
            let _pin = index.try_pin("pinned.md").unwrap();
            index.touch("live.md", 9);
            index.touch("live.md", 3);
            assert_eq!(index.last_attach("live.md"), 9);
            fill(&index, 10_000, 13);

            let root = store.root().to_path_buf();
            let observer = index.clone();
            let removed = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&removed);
            let _watch = stages::observe(move |at, rel, stage| {
                if at == root && stage == Stage::Unlink {
                    assert!(observer.state.try_lock().is_ok());
                    let other = observer.clone();
                    assert!(std::thread::spawn(move || other.try_pin("a.md"))
                        .join()
                        .unwrap()
                        .is_none());
                    seen.lock().unwrap().push(rel.to_owned());
                }
                Ok(())
            });
            logged("Keys", 4, || {
                let pending = index.reserve(store, "new.md", 2).unwrap();
                assert!(pending.keep_tail());
                assert_eq!(totals(&index), (10_000, 11));
            });
            assert_eq!(*removed.lock().unwrap(), [a.tail, a.record]);
            assert_eq!(totals(&index), (9999, 9));
            assert_eq!(cache_size(store, &b).unwrap(), 1);
        }

        #[test]
        fn byte_pressure_skips_empty_pinned_claimed_and_unsettled_histories() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            history(store, "empty.md", 0, b"");
            history(store, "pin.md", 1, b"p");
            history(store, "claim/a.md", 1, b"c");
            history(store, "debt.md", 1, b"d");
            let victim = history(store, "tail.md", 2, b"tail");
            index.inventory(&ws).unwrap();
            let _pin = index.try_pin("pin.md").unwrap();
            index.protect("debt.md", true);
            let prefixes = ["claim".to_owned()];
            let _claim = index
                .try_claim(&prefixes, &index.paths(&prefixes).unwrap())
                .unwrap()
                .unwrap();
            fill(&index, 600, 128 * 1024 * 1024);
            logged("Bytes", 4, || {
                let first = index.reserve(store, "new.md", 4).unwrap();
                assert!(first.keep_tail());
                let second = index.reserve(store, "second.md", 1).unwrap();
                assert!(!second.keep_tail());
                assert_eq!(totals(&index), (602, 128 * 1024 * 1024));
            });
            assert_eq!(totals(&index), (600, 128 * 1024 * 1024 - 4));
            assert_eq!(cache_size(store, &victim).unwrap(), 0);
            assert!(matches!(victim.read(store).unwrap(), Metadata::Images(_)));
        }

        #[test]
        fn uncertain_unlink_is_never_credited_and_does_not_remove_the_record() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let victim = history(store, "held.md", 0, b"tail");
            index.inventory(&ws).unwrap();
            fill(&index, 10_000, 4);
            let root = store.root().to_path_buf();
            let fault = stages::observe(move |at, _, stage| {
                if at == root && stage == Stage::UnlinkDirSync {
                    return Err(std::io::Error::other("unproved unlink"));
                }
                Ok(())
            });
            assert!(index.reserve(store, "next.md", 1).is_err());
            drop(fault);
            assert_eq!(totals(&index), (10_000, 4));
            assert_eq!(cache_size(store, &victim).unwrap(), 0);
            assert!(matches!(victim.read(store).unwrap(), Metadata::Images(_)));
            index.retire(store, "held.md").unwrap();
            assert_eq!(totals(&index), (9999, 0));
        }

        #[test]
        fn cache_removal_after_a_switch_keeps_its_charge_until_proved() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let mut document = numbered();
            let _pin = index.try_pin("a.md").unwrap();
            let publish = |doc: &History| {
                doc.clean(&ws, &index, "a.md", || Outcome::Done(()))
                    .into_result()
                    .unwrap();
            };
            publish(&document);
            let before = totals(&index);
            assert!(before.1 > 0);
            let root = store.root().to_path_buf();
            let fault = stages::observe(move |at, _, stage| {
                if at == root && stage == Stage::UnlinkDirSync {
                    return Err(std::io::Error::other("unproved removal"));
                }
                Ok(())
            });
            document.tail = Tail::new(1, "file");
            publish(&document);
            assert_eq!(cache_size(store, &Key::new("a.md").unwrap()).unwrap(), 0);
            assert_eq!(totals(&index), before);
            drop(fault);
            publish(&document);
            assert_eq!(totals(&index), (1, 0));
        }

        #[test]
        fn uncertain_cache_unlink_must_sync_absence_before_crediting_bytes() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let key = history(store, "a.md", 1, b"tail");
            index.inventory(&ws).unwrap();
            fill(&index, 600, 128 * 1024 * 1024);
            let root = store.root().to_path_buf();
            let fault = stages::observe(move |at, _, stage| {
                if at == root && stage == Stage::UnlinkDirSync {
                    return Err(std::io::Error::other("unproved cache removal"));
                }
                Ok(())
            });
            for _ in 0..2 {
                assert!(!index.reserve(store, "new.md", 4).unwrap().keep_tail());
                assert_eq!(cache_size(store, &key).unwrap(), 0);
                assert_eq!(totals(&index), (600, 128 * 1024 * 1024));
            }
            drop(fault);
            logged("Bytes", 4, || {
                assert!(index.reserve(store, "new.md", 4).unwrap().keep_tail());
            });
            assert_eq!(totals(&index), (600, 128 * 1024 * 1024 - 4));
            assert!(matches!(key.read(store).unwrap(), Metadata::Images(_)));
        }

        #[test]
        fn uncertain_record_unlink_fences_publication_until_retirement_is_retried() {
            use std::sync::atomic::{AtomicUsize, Ordering};

            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let key = history(store, "a.md", 1, b"tail");
            index.inventory(&ws).unwrap();
            let _pin = index.try_pin("a.md").unwrap();
            let root = store.root().to_path_buf();
            let syncs = AtomicUsize::new(0);
            let fault = stages::observe(move |at, _, stage| {
                if at == root
                    && stage == Stage::UnlinkDirSync
                    && syncs.fetch_add(1, Ordering::Relaxed) == 1
                {
                    return Err(std::io::Error::other("unproved selector removal"));
                }
                Ok(())
            });
            assert!(index.retire(store, "a.md").is_err());
            drop(fault);
            index.protect("a.md", true);
            assert!(!index.unsettled("a.md"));
            assert!(matches!(key.read(store).unwrap(), Metadata::Missing));
            assert_eq!(totals(&index), (1, 0));
            index.inventory(&ws).unwrap();
            assert_eq!(totals(&index), (1, 0));
            assert!(index.retiring("a.md"));
            assert!(index.persisted("a.md"));
            assert!(index.reserve(store, "a.md", 0).is_err());
            index.retire(store, "a.md").unwrap();
            assert!(!index.retiring("a.md"));
            assert!(!index.persisted("a.md"));
            assert!(index.pinned("a.md"));
            assert_eq!(totals(&index), (0, 0));
        }

        #[test]
        fn sweep_requires_draft_mode_positive_absence_and_no_pins_pairs_or_debt() {
            let (_config, _root, ws, index) = fixture();
            let store = ws.editor_sessions().unwrap();
            let gone = history(store, "gone.md", 0, b"tail");
            for name in ["kept.md", "protected.md", "pin.md", "pair.md", "journal.md"] {
                history(store, name, 0, b"");
            }
            ws.write_text("kept.md", "kept").unwrap();
            let draft = ws.create_draft("held", "draft.md", "draft").unwrap();
            write(store, "v1/documents/pair.md.json");
            write(store, "v1/documents/journal.md.journal");
            index.inventory(&ws).unwrap();
            let _pin = index.try_pin("pin.md").unwrap();
            index.protect("protected.md", true);
            index.sweep(&ws, GoneFiles::Leave);
            assert_eq!(totals(&index), (6, 4));
            logged("Gone", 4, || index.sweep(&ws, GoneFiles::Draft));
            assert_eq!(totals(&index), (5, 0));
            assert!(matches!(gone.read(store).unwrap(), Metadata::Missing));
            assert_eq!(ws.draft_id("held").unwrap(), draft);
            assert!(index.retire(store, "pair.md").is_err());
        }
    }
}

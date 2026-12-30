//! The records of a move in a workspace's editor store, their codec, and the
//! store's proved reads of them.
//!
//! A move that has to survive a crash writes down what it is about to do
//! before it touches the user's tree. `moves/<intent id>.json` holds one
//! move's record, open from its first write and done, at the same name, once
//! the move is complete. `moves-held/<intent id>.json` holds a held envelope:
//! an open record with the paths and the private names whose fate a restart
//! could not decide.
//!
//! A record is compact JSON with its keys in one fixed sequence, every key
//! present and `null` where unused, every integer but `format` an unsigned
//! decimal string, and a last key `sha256` over the values before it. A
//! reader accepts only the exact bytes the encoder writes for the value they
//! decode to, with the digest and the record's own rules right; anything
//! else at a record's name is malformed, which is never the same as absent.
//!
//! Opening the store writes nothing and makes no directory: each directory
//! is made by the first record written into it, so one that is absent holds
//! no record. The reads answer a record as a decision only once a fresh
//! barrier in the same call proved its bytes durable under its name
//! ([`MoveStore::open_intents`], [`MoveStore::done_mappings`]).
//!
//! A write takes the value its owner holds and can be repeated: it reads the
//! record's name first, creates a record only where the name holds nothing
//! and removes one only while the name holds its owner's bytes, and a record
//! found already written counts only once a barrier proved it
//! ([`MoveStore::hold`], [`MoveStore::remove_open`],
//! [`MoveStore::remove_held`], [`MoveStore::prune_done`]).
//!
//! A held envelope changes one step at a time, each step a replacement of
//! its file that goes through only while the name holds the very bytes of
//! the envelope its owner holds, and that never leaves the name empty
//! ([`MoveStore::advance_held`], [`MoveStore::release_path`],
//! [`MoveStore::clear_private_debt`]).
//!
//! A move's open record is created with the place the store gives it in
//! the sequence of its moves, one above every place a record of the store
//! holds, and changes as a held envelope does, by a replacement over its
//! owner's bytes ([`MoveStore::seal_open`], [`MoveStore::amend`],
//! [`MoveStore::switch`]). While a value of this process owns a move, no
//! other takes it ([`MoveStore::own`]).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::ser::SerializeSeq as _;
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

use crate::error::{ChanError, Result};
use crate::file_identity::FileNumber;
use crate::fs_ops;
use crate::move_volume::{MoveWitness, RootFields, RootVolume};
use crate::sidecar_store::{Outcome, SidecarStore, StrictRead};
use crate::workspace::{MoveManifest, RECOVERY_RECORD_LIMIT};

/// The directory of the editor store that holds each move's record.
const MOVES: &str = "moves";

/// The directory of the editor store that holds the held envelopes.
const MOVES_HELD: &str = "moves-held";

/// The directory of the editor store where an entry of the store a move
/// takes between two of its names waits between its two renames, under a
/// name of that move's own ([`lineage_tmp_of`], [`alias_tmp_of`]).
pub(crate) const MOVES_TMP: &str = "moves-tmp";

/// The one format a record is written in and read as.
const FORMAT: u8 = 1;

/// A `u64` as a record spells every integer but `format`: an unsigned
/// decimal string, read only in its canonical spelling.
mod decimal {
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse(&text).ok_or_else(|| D::Error::custom("not a canonical decimal string"))
    }

    /// The number `text` spells canonically: digits alone, with no sign and
    /// no leading zero but in `0` itself.
    pub(super) fn parse(text: &str) -> Option<u64> {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        if digits && (text == "0" || !text.starts_with('0')) {
            text.parse().ok()
        } else {
            None
        }
    }

    /// A number where no field attribute can name this module: inside an
    /// option, and as an element of the array a digest is taken over.
    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    pub(super) struct Text(#[serde(with = "super::decimal")] pub(super) u64);
}

/// An optional `u64`: `null`, or the decimal string of [`decimal`].
mod decimal_opt {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::decimal::Text;

    pub(super) fn serialize<S: Serializer>(
        value: &Option<u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Text).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<u64>, D::Error> {
        Ok(Option::<Text>::deserialize(deserializer)?.map(|text| text.0))
    }
}

/// A move's record as its file spells it, key by key in this sequence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct IntentWire {
    format: u8,
    intent_id: String,
    #[serde(with = "decimal")]
    order: u64,
    src: String,
    dst: String,
    kind: EntryKind,
    src_identity: IdentityWire,
    parents: ParentsWire,
    case_only: bool,
    private_leaf: Option<String>,
    probe_leaf: Option<String>,
    placeholder: Option<Stamp>,
    case_spare: Option<SpareWire>,
    beside: Option<String>,
    lineage_tmp: Option<String>,
    aliases: Vec<AliasWire>,
    moved_lineages: Vec<LineageWire>,
    sources: Vec<SourceWire>,
    files: Vec<PartWire>,
    installed: bool,
    state: IntentState,
    #[serde(with = "decimal")]
    created_at: u64,
    #[serde(with = "decimal_opt")]
    completed_at: Option<u64>,
    sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum EntryKind {
    File,
    Dir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum IntentState {
    Open,
    Done,
}

/// The moved entry's identity at its source, in the shape of the platform
/// that wrote the record: the keys alone tell the two apart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum IdentityWire {
    Unix(UnixIdentity),
    Windows(WindowsIdentity),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct UnixIdentity {
    fs: String,
    #[serde(with = "decimal")]
    root_dev: u64,
    #[serde(with = "decimal")]
    root_ino: u64,
    #[serde(with = "decimal")]
    dev: u64,
    #[serde(with = "decimal")]
    ino: u64,
    volume: VolumeWire,
    #[serde(with = "decimal_opt")]
    subvol: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct VolumeWire {
    fsid: Option<[String; 2]>,
    uuid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WindowsIdentity {
    fs: String,
    volume_guid: String,
    #[serde(with = "decimal")]
    serial: u64,
    root_id: String,
    id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ParentsWire {
    src: Stamp,
    dst: Stamp,
}

/// An entry's recorded file number: a device and an inode, both decimal, in
/// a record of the Unix shape; no device and a 128-bit file id as 32 hex
/// digits in one of the Windows shape, whose volume is its identity's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    #[serde(with = "decimal_opt")]
    pub(crate) dev: Option<u64>,
    pub(crate) id: String,
}

impl Stamp {
    /// The file number this stamp records in a record whose identity is
    /// `identity`, or `None` where the stamp is not of that identity's
    /// shape.
    fn number(&self, identity: &IdentityWire) -> Option<FileNumber> {
        match (identity, self.dev) {
            (IdentityWire::Unix(_), Some(dev)) => {
                Some(FileNumber::unix(dev, decimal::parse(&self.id)?))
            }
            (IdentityWire::Windows(windows), None) => {
                Some(FileNumber::from_id_info(windows.serial, unhex(&self.id)?))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SpareWire {
    leaf: String,
    witness: Option<Stamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AliasWire {
    from: String,
    to: String,
    tmp: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LineageWire {
    path: String,
    epoch: String,
    new_path: String,
    landed: Option<LandedWire>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LandedWire {
    id: String,
    #[serde(with = "decimal")]
    len: u64,
    sha256: String,
    #[serde(with = "decimal_opt")]
    version: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SourceWire {
    path: String,
    new_path: String,
    kind: SourceKind,
    state: SourceState,
    #[serde(with = "decimal_opt")]
    dev: Option<u64>,
    id: String,
    #[serde(with = "decimal")]
    len: u64,
    sha256: String,
}

/// What kind of file a move represents by one of its sources
/// ([`MoveSource`](crate::MoveSource)). A record spells it in lowercase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// A document: the source of a document history the move carries.
    Document,
    /// A drawing: the source of a scene the move carries.
    Drawing,
}

/// How the editor held a file a move represents when the move was sealed,
/// as the caller of the move gives it ([`MoveSource`](crate::MoveSource)).
/// A record keeps the value, spelled in lowercase; nothing in this crate
/// decides from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceState {
    /// Recorded as `clean`.
    Clean,
    /// Recorded as `dirty`.
    Dirty,
    /// Recorded as `conflicted`.
    Conflicted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PartWire {
    path: String,
    new_path: String,
    part: PartKind,
    before: SizedHash,
    after: SizedHash,
    old_token: Option<String>,
}

/// Which file of the editor store a part of a move is
/// ([`MovedPart`](crate::MovedPart)). A record spells it in lowercase, and
/// the parts of one path sort in this sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartKind {
    /// The record of a document's history.
    Lineage,
    /// The tail of a document's history.
    Tail,
    /// A document's recovery record.
    Document,
    /// The journal beside a document's recovery record. A move carries one
    /// only with the record it is beside.
    Journal,
    /// A drawing's recovery record.
    Scene,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SizedHash {
    #[serde(with = "decimal")]
    len: u64,
    sha256: String,
}

/// A held envelope as its file spells it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HeldWire {
    format: u8,
    open: IntentWire,
    private_pending: Vec<DebtWire>,
    paths: Vec<HeldPathWire>,
    sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DebtWire {
    path: String,
    role: PrivateRole,
    witness: Option<Stamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HeldPathWire {
    path: String,
    new_path: String,
    phase: HeldPhase,
    draft: Option<DraftWire>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DraftWire {
    name: String,
    id: String,
    #[serde(with = "decimal")]
    len: u64,
    sha256: String,
}

/// The values of a move's record before its `sha256`, as the one array its
/// digest is taken over: each spelled as the record spells it.
struct IntentValues<'a>(&'a IntentWire);

impl Serialize for IntentValues<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let wire = self.0;
        let mut values = serializer.serialize_seq(Some(23))?;
        values.serialize_element(&wire.format)?;
        values.serialize_element(&wire.intent_id)?;
        values.serialize_element(&decimal::Text(wire.order))?;
        values.serialize_element(&wire.src)?;
        values.serialize_element(&wire.dst)?;
        values.serialize_element(&wire.kind)?;
        values.serialize_element(&wire.src_identity)?;
        values.serialize_element(&wire.parents)?;
        values.serialize_element(&wire.case_only)?;
        values.serialize_element(&wire.private_leaf)?;
        values.serialize_element(&wire.probe_leaf)?;
        values.serialize_element(&wire.placeholder)?;
        values.serialize_element(&wire.case_spare)?;
        values.serialize_element(&wire.beside)?;
        values.serialize_element(&wire.lineage_tmp)?;
        values.serialize_element(&wire.aliases)?;
        values.serialize_element(&wire.moved_lineages)?;
        values.serialize_element(&wire.sources)?;
        values.serialize_element(&wire.files)?;
        values.serialize_element(&wire.installed)?;
        values.serialize_element(&wire.state)?;
        values.serialize_element(&decimal::Text(wire.created_at))?;
        values.serialize_element(&wire.completed_at.map(decimal::Text))?;
        values.end()
    }
}

/// The values of a held envelope before its `sha256`, its open record
/// spelled whole, as that record's own bytes.
struct HeldValues<'a>(&'a HeldWire);

impl Serialize for HeldValues<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let wire = self.0;
        let mut values = serializer.serialize_seq(Some(4))?;
        values.serialize_element(&wire.format)?;
        values.serialize_element(&wire.open)?;
        values.serialize_element(&wire.private_pending)?;
        values.serialize_element(&wire.paths)?;
        values.end()
    }
}

/// The bytes of a record: compact JSON, the keys in their declared
/// sequence, every key present.
fn encode(wire: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(wire)
}

/// The digest a record carries: the lowercase hex SHA-256 of `values`, the
/// array of its values before `sha256`, encoded as the record is.
fn digest_of(values: &impl Serialize) -> Option<String> {
    Some(format!("{:x}", Sha256::digest(encode(values).ok()?)))
}

/// The `N` bytes `text` spells as exactly `2 * N` lowercase hex digits.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let nibble = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let digits = text.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let mut bytes = [0u8; N];
    for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
        let [high, low] = pair else {
            return None;
        };
        *byte = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(bytes)
}

/// Whether `text` is an id of 128 bits: 32 lowercase hex digits.
pub(crate) fn is_id(text: &str) -> bool {
    unhex::<16>(text).is_some()
}

/// Whether `name` is one path component spelled as it is stored: not empty,
/// not `.` or `..`, and holding no separator.
fn is_component(name: &str) -> bool {
    fs_ops::validate_rel(name)
        .is_ok_and(|path| path.iter().count() == 1 && path.as_os_str() == name)
}

/// Whether `text` spells a UUID as a record does: 32 lowercase hex digits
/// in groups of 8, 4, 4, 4 and 12, with a hyphen between two groups.
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    let lengths = groups.iter().map(|group| group.len());
    lengths.eq([8, 4, 4, 4, 12]) && is_id(&groups.concat())
}

/// Whether `path` is a relative path spelled as it is stored: its
/// components joined by `/`, none empty, `.` or `..`.
fn is_stored(path: &str) -> bool {
    fs_ops::validate_rel(path).is_ok_and(|rel| fs_ops::rel_path_text(&rel) == path)
}

/// Where the move `wire` records takes `path`: the destination for the
/// moved entry's own path and, where the entry is a folder, the same path
/// under the destination for a path under the source. `None` for any other
/// path, which the move carries nowhere.
fn moved_to(wire: &IntentWire, path: &str) -> Option<String> {
    if path == wire.src {
        return Some(wire.dst.clone());
    }
    let under = path.strip_prefix(wire.src.as_str())?;
    let inside = wire.kind == EntryKind::Dir && under.starts_with('/');
    inside.then(|| format!("{}{under}", wire.dst))
}

/// The folder of the stored path `path`: what precedes its last component,
/// which is the empty path for a path of one component.
fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// The last component of the stored path `path`.
fn leaf_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, leaf)| leaf)
}

/// The store-relative directory of the editor's histories for the
/// document at the workspace path `path`, or for every document under the
/// folder at `path` where `folder`: `lineage`, then `/d/<component>` for
/// each component of `path` but its last, then `/d/<last>` for a folder or
/// `/f/<last>` for a file. This is the editor's own layout of its
/// histories, the directory a move takes whole from its source's name to
/// its destination's. A path that is not relative and spelled as it is
/// stored is refused.
pub(crate) fn lineage_root(path: &str, folder: bool) -> Result<String> {
    if !is_stored(path) {
        return Err(ChanError::Io(format!(
            "the path {path:?} is not a relative path as it is stored"
        )));
    }
    let mut root = String::from("lineage");
    if let Some((dirs, _)) = path.rsplit_once('/') {
        for component in dirs.split('/') {
            root.push_str("/d/");
            root.push_str(component);
        }
    }
    root.push_str(if folder { "/d/" } else { "/f/" });
    root.push_str(leaf_of(path));
    Ok(root)
}

/// The store-relative name the root of the histories of the move
/// `intent_id` goes through between its two names, where its record
/// declares one: a name in [`MOVES_TMP`] that is the move's own, outside
/// the directory of the root's two names and of every other root.
fn lineage_tmp_of(intent_id: &str) -> String {
    format!("{MOVES_TMP}/{intent_id}-root")
}

/// The store-relative name the store entry a move renames where it stands,
/// its alias at place `k` among the record's `aliases`, goes through
/// between its two names: a name in [`MOVES_TMP`] that is the move's own.
fn alias_tmp_of(intent_id: &str, k: usize) -> String {
    format!("{MOVES_TMP}/{intent_id}-a{k}")
}

/// The store-relative name of the file `part` of the document or drawing
/// at the workspace path `path`, in the editor's own layout:
/// `v1/documents/<path>.json` for a document's record and
/// `v1/documents/<path>.journal` for its journal, `v1/scenes/<path>.json`
/// for a drawing's, and the files `record` and `tail` in the directory of
/// the document's histories ([`lineage_root`]). A path that is not
/// relative and spelled as it is stored is refused.
pub(crate) fn part_rel(path: &str, part: PartKind) -> Result<String> {
    if !is_stored(path) {
        return Err(ChanError::Io(format!(
            "the path {path:?} is not a relative path as it is stored"
        )));
    }
    let records = crate::sidecar_store::RECOVERY_RECORDS;
    Ok(match part {
        PartKind::Lineage => format!("{}/record", lineage_root(path, false)?),
        PartKind::Tail => format!("{}/tail", lineage_root(path, false)?),
        PartKind::Document => format!("{records}/documents/{path}.json"),
        PartKind::Journal => format!("{records}/documents/{path}.journal"),
        PartKind::Scene => format!("{records}/scenes/{path}.json"),
    })
}

/// The bytes of the record `bytes` with the path it records as its own
/// changed: the first `"path":` followed by `from` becomes `"path":`
/// followed by `to`, each a JSON string as the record spells it, quotes
/// included. Nothing else of the record is read. `None` where `bytes`
/// hold no such token.
pub(crate) fn relocate_token(bytes: &[u8], from: &str, to: &str) -> Option<Vec<u8>> {
    const KEY: &[u8] = b"\"path\":";
    let mut token = KEY.to_vec();
    token.extend_from_slice(from.as_bytes());
    let at = bytes
        .windows(token.len())
        .position(|window| window == token.as_slice())?;
    let mut relocated = Vec::with_capacity(bytes.len() + to.len());
    relocated.extend_from_slice(&bytes[..at]);
    relocated.extend_from_slice(KEY);
    relocated.extend_from_slice(to.as_bytes());
    relocated.extend_from_slice(&bytes[at + token.len()..]);
    Some(relocated)
}

/// Whether the store-relative `name` is `top` or lies under it, by whole
/// components.
fn at_or_under(name: &str, top: &str) -> bool {
    name.strip_prefix(top)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The tree of the editor store that holds the file `part` of a document
/// or a drawing in [`part_rel`]'s layout, other than the histories'.
fn records_tree(part: PartKind) -> Option<String> {
    let records = crate::sidecar_store::RECOVERY_RECORDS;
    match part {
        PartKind::Document | PartKind::Journal => Some(format!("{records}/documents")),
        PartKind::Scene => Some(format!("{records}/scenes")),
        PartKind::Lineage | PartKind::Tail => None,
    }
}

/// Whether the store entry the record `wire` declares as renamed where it
/// stands, to the name `to`, holds a part the move carries and nothing
/// the move does not: `to` is the new name of a declared part
/// ([`part_rel`]), or a directory above it at or under the destination's
/// own name in that part's tree, `<tree>/<dst>`, which for a file's move
/// is no directory above any part (each part is named `<tree>/<dst>`
/// with a suffix), so there `to` is the part's own name; in the tree of
/// the histories it lies under the destination's root ([`lineage_root`]),
/// which only the root's own renames take.
fn holds_its_parts(wire: &IntentWire, to: &str) -> bool {
    let folder = wire.kind == EntryKind::Dir;
    let root = lineage_root(&wire.dst, folder);
    wire.files.iter().any(|part| {
        let Ok(new) = part_rel(&part.new_path, part.part) else {
            return false;
        };
        if !at_or_under(&new, to) {
            return false;
        }
        match records_tree(part.part) {
            Some(tree) => new == to || at_or_under(to, &format!("{tree}/{}", wire.dst)),
            None => root
                .as_ref()
                .is_ok_and(|root| to != root && at_or_under(to, root)),
        }
    })
}

/// Whether the record `wire` declares a history of a document: a moved
/// lineage, or a part that is a history's record or tail. A move that
/// declares none moves no root of histories.
fn declares_history(wire: &IntentWire) -> bool {
    !wire.moved_lineages.is_empty()
        || wire
            .files
            .iter()
            .any(|part| matches!(part.part, PartKind::Lineage | PartKind::Tail))
}

/// The path of the private name the open record `open` seals for `role`:
/// the name in the folder of the source, or for the probe in the folder of
/// the destination, which are the two folders whose identity the record
/// seals with it. `None` where the record seals no name for the role.
fn sealed_name(open: &IntentWire, role: PrivateRole) -> Option<String> {
    let spare = open.case_spare.as_ref();
    let (entry, leaf) = match role {
        PrivateRole::PrivateLeaf => (&open.src, open.private_leaf.as_deref()),
        PrivateRole::ProbeLeaf => (&open.dst, open.probe_leaf.as_deref()),
        PrivateRole::CaseSpare => (&open.src, spare.map(|spare| spare.leaf.as_str())),
        PrivateRole::Beside => (&open.src, open.beside.as_deref()),
    };
    let (folder, leaf) = (folder_of(entry), leaf?);
    Some(if folder.is_empty() {
        leaf.to_string()
    } else {
        format!("{folder}/{leaf}")
    })
}

/// The private names the open record `open` seals, each as the one path
/// component it is: the private name, the probe name and the spare.
fn private_leaves(open: &IntentWire) -> impl Iterator<Item = &str> {
    let spare = open.case_spare.as_ref().map(|spare| spare.leaf.as_str());
    let leaves = [
        open.private_leaf.as_deref(),
        open.probe_leaf.as_deref(),
        spare,
    ];
    leaves.into_iter().flatten()
}

/// The identity a record gives the entry `witness` is of, in the shape of
/// the platform that numbered it, or why it has none: an entry and a root
/// numbered in two shapes, and a root whose volume is not named as its
/// numbers' shape names one.
fn identity_of(witness: &MoveWitness) -> std::result::Result<IdentityWire, &'static str> {
    const SHAPES: &str = "its entry and its root are not numbered as one platform numbers them";
    let (root, entry) = (witness.root_number.stamp(), witness.entry.stamp());
    let fields = &witness.root;
    let inode = |id: &str| decimal::parse(id).ok_or(SHAPES);
    match (&fields.volume, root.dev, entry.dev) {
        (RootVolume::Guid { guid, serial }, None, None) => {
            Ok(IdentityWire::Windows(WindowsIdentity {
                fs: fields.fs.clone(),
                volume_guid: guid.clone(),
                serial: *serial,
                root_id: root.id,
                id: entry.id,
            }))
        }
        (RootVolume::Fsid(_) | RootVolume::Uuid(_), Some(root_dev), Some(dev)) => {
            let volume = match &fields.volume {
                RootVolume::Fsid([low, high]) => VolumeWire {
                    fsid: Some([low.to_string(), high.to_string()]),
                    uuid: None,
                },
                RootVolume::Uuid(uuid) => VolumeWire {
                    fsid: None,
                    uuid: Some(uuid.clone()),
                },
                RootVolume::Guid { .. } => return Err(SHAPES),
            };
            Ok(IdentityWire::Unix(UnixIdentity {
                fs: fields.fs.clone(),
                root_dev,
                root_ino: inode(&root.id)?,
                dev,
                ino: inode(&entry.id)?,
                volume,
                subvol: fields.subvol,
            }))
        }
        _ => Err(SHAPES),
    }
}

/// The record `wire` spells once it carries the digest of its values, as a
/// reader decodes its bytes, or why a reader would refuse them. A writer
/// writes only what this answers, so every rule a reader asks of a record
/// is asked of each one before it is written.
fn record_of(mut wire: IntentWire) -> std::result::Result<MoveIntent, &'static str> {
    const ENCODING: &str = "it cannot be encoded";
    wire.sha256 = digest_of(&IntentValues(&wire)).ok_or(ENCODING)?;
    intent_of(&encode(&wire).map_err(|_| ENCODING)?)
}

/// What the bytes of one file of a record directory decode to. A file that
/// is malformed is there, and says nothing of its move: it is never read as
/// an absent record.
#[derive(Debug)]
enum Decoded<T> {
    Record(T),
    /// No record, and why.
    Malformed(&'static str),
}

impl<T> Decoded<T> {
    fn map<U>(self, with: impl FnOnce(T) -> U) -> Decoded<U> {
        match self {
            Self::Record(record) => Decoded::Record(with(record)),
            Self::Malformed(why) => Decoded::Malformed(why),
        }
    }
}

impl<T> From<std::result::Result<T, &'static str>> for Decoded<T> {
    fn from(decoded: std::result::Result<T, &'static str>) -> Self {
        match decoded {
            Ok(record) => Self::Record(record),
            Err(why) => Self::Malformed(why),
        }
    }
}

/// Decode the bytes of a file under `moves/`: an open or a done record.
fn decode(bytes: &[u8]) -> Decoded<MoveIntent> {
    intent_of(bytes).into()
}

/// Decode the bytes of a file under `moves-held/`: a held envelope.
fn decode_held(bytes: &[u8]) -> Decoded<HeldMove> {
    held_of(bytes).into()
}

/// The value `bytes` spell, when they are within the bound of a record and
/// are exactly the bytes the encoder writes for that value. The comparison
/// is what refuses a key the value does not have, keys in another sequence,
/// white space, a number spelled another way and a `null` left out.
fn strict<T: Serialize + DeserializeOwned>(bytes: &[u8]) -> std::result::Result<T, &'static str> {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > RECOVERY_RECORD_LIMIT {
        return Err("it is longer than a record may be");
    }
    let wire: T = serde_json::from_slice(bytes).map_err(|_| "it is not the JSON of a record")?;
    match encode(&wire) {
        Ok(again) if again == bytes => Ok(wire),
        _ => Err("its bytes are not the encoding of what they hold"),
    }
}

fn intent_of(bytes: &[u8]) -> std::result::Result<MoveIntent, &'static str> {
    let wire: IntentWire = strict(bytes)?;
    if wire.format != FORMAT {
        return Err("its format is not one this reader knows");
    }
    if digest_of(&IntentValues(&wire)).as_deref() != Some(wire.sha256.as_str()) {
        return Err("its digest is not that of its values");
    }
    let landed = landed_of(&wire)?;
    Ok(MoveIntent {
        wire,
        landed,
        bytes: bytes.to_vec(),
    })
}

/// The rules a record with the right bytes and digest must also keep, and
/// what each of its lineages landed as, `None` for one that has not landed.
fn landed_of(wire: &IntentWire) -> std::result::Result<Vec<Option<Landed>>, &'static str> {
    const DIGEST: &str = "a digest is not 64 lowercase hex digits";

    if !is_id(&wire.intent_id) {
        return Err("its intent id is not 32 lowercase hex digits");
    }
    let identity = &wire.src_identity;
    match identity {
        IdentityWire::Unix(unix) => {
            if !matches!(unix.fs.as_str(), "ext4" | "btrfs" | "apfs") {
                return Err("its file system is not one of its identity's shape");
            }
            if unix.root_dev != unix.dev {
                return Err("its entry is not on the device of its root");
            }
            if unix.root_ino == 0 || unix.ino == 0 {
                return Err("an inode of its identity is zero");
            }
            let volume = &unix.volume;
            if unix.fs == "apfs" && volume.fsid.is_some() {
                return Err("an apfs volume is named by an fsid");
            }
            if unix.fs != "apfs" && volume.uuid.is_some() {
                return Err("an ext4 or btrfs volume is named by a uuid");
            }
        }
        IdentityWire::Windows(windows) => {
            if windows.fs != "ntfs" {
                return Err("its file system is not one of its identity's shape");
            }
            if !is_id(&windows.root_id) || !is_id(&windows.id) {
                return Err("a file id of its identity is not 32 lowercase hex digits");
            }
        }
    }
    let spare = wire.case_spare.as_ref();
    let stamps = [
        Some(&wire.parents.src),
        Some(&wire.parents.dst),
        wire.placeholder.as_ref(),
        spare.and_then(|spare| spare.witness.as_ref()),
    ];
    if !stamps
        .into_iter()
        .flatten()
        .all(|stamp| stamp.number(identity).is_some())
    {
        return Err("a stamp is not of its identity's shape");
    }

    // Every path the move carries, with where the record says it goes: its
    // lineages', then its sources', then its store parts'.
    let lineage_paths = wire
        .moved_lineages
        .iter()
        .map(|at| (&at.path, &at.new_path));
    let source_paths = wire.sources.iter().map(|at| (&at.path, &at.new_path));
    let part_paths = wire.files.iter().map(|at| (&at.path, &at.new_path));
    let carried: Vec<_> = lineage_paths
        .chain(source_paths)
        .chain(part_paths)
        .collect();
    let aliased = wire
        .aliases
        .iter()
        .flat_map(|alias| [&alias.from, &alias.to]);
    let from = carried.iter().map(|(path, _)| *path);
    let mut spelled = [&wire.src, &wire.dst]
        .into_iter()
        .chain(from)
        .chain(aliased);
    if !spelled.all(|path| is_stored(path)) {
        return Err("a path is not a relative path as it is stored");
    }
    // A new path is the destination with what follows the source in its
    // path, so it is spelled as stored wherever those two are.
    let moved =
        |(path, new_path): &(&String, &String)| moved_to(wire, path).as_ref() == Some(*new_path);
    if !carried.iter().all(moved) {
        return Err("a new path is not its path with the source replaced by the destination");
    }

    let sources = &wire.sources;
    for source in sources {
        let stamp = Stamp {
            dev: source.dev,
            id: source.id.clone(),
        };
        if stamp.number(identity).is_none() {
            return Err("a source's stamp is not of its identity's shape");
        }
        unhex::<32>(&source.sha256).ok_or(DIGEST)?;
    }
    if !sources.is_sorted_by(|first, next| first.path < next.path) {
        return Err("its sources are not sorted by path, each path once");
    }
    let source_of = |path: &str| {
        let found = sources.binary_search_by(|source| source.path.as_str().cmp(path));
        found.ok().and_then(|at| sources.get(at))
    };
    let lineages = &wire.moved_lineages;
    let sourced = |lineage: &LineageWire| source_of(&lineage.path).is_some();
    if !lineages.iter().all(sourced) {
        return Err("a moved lineage has no source");
    }
    let mut drawings = wire
        .files
        .iter()
        .filter(|part| part.part == PartKind::Scene);
    if !drawings.all(|part| source_of(&part.path).is_some()) {
        return Err("a moved drawing has no source");
    }
    // A source is joined to what it is the evidence of by its kind as well
    // as by its path: a lineage is a document's, a scene a drawing's.
    let of_kind =
        |path: &str, kind: SourceKind| source_of(path).is_none_or(|source| source.kind == kind);
    if !lineages
        .iter()
        .all(|lineage| of_kind(&lineage.path, SourceKind::Document))
    {
        return Err("a moved lineage's source is not a document");
    }
    let mut scenes = wire
        .files
        .iter()
        .filter(|part| part.part == PartKind::Scene);
    if !scenes.all(|part| of_kind(&part.path, SourceKind::Drawing)) {
        return Err("a moved drawing's source is not a drawing");
    }

    if !lineages.is_sorted_by(|first, next| first.path < next.path) {
        return Err("its lineages are not sorted by path, each path once");
    }
    if !lineages.iter().all(|lineage| is_id(&lineage.epoch)) {
        return Err("a lineage's epoch is not 32 lowercase hex digits");
    }
    let ordered =
        |first: &PartWire, next: &PartWire| (&first.path, first.part) < (&next.path, next.part);
    if !wire.files.is_sorted_by(ordered) {
        return Err("its files are not sorted by path and part, each part once");
    }
    for part in &wire.files {
        unhex::<32>(&part.before.sha256).ok_or(DIGEST)?;
        unhex::<32>(&part.after.sha256).ok_or(DIGEST)?;
    }
    let depth = |alias: &AliasWire| alias.from.bytes().filter(|byte| *byte == b'/').count();
    let ordered = |first: &AliasWire, next: &AliasWire| {
        (depth(first), &first.from) < (depth(next), &next.from)
    };
    if !wire.aliases.is_sorted_by(ordered) {
        return Err("its aliases are not sorted by depth and name, each name once");
    }
    // An alias renames a store entry where it stands.
    let renamed = |alias: &AliasWire| {
        folder_of(&alias.from) == folder_of(&alias.to) && alias.from != alias.to
    };
    if !wire.aliases.iter().all(renamed) {
        return Err("an alias's two names are not two names in one directory");
    }

    let made = [
        wire.private_leaf.as_deref(),
        wire.probe_leaf.as_deref(),
        spare.map(|spare| spare.leaf.as_str()),
    ];
    if !made.into_iter().flatten().all(fs_ops::is_made_temp_name) {
        return Err("a private name is not one the atomic writer makes");
    }
    if !wire.beside.as_deref().into_iter().all(is_component) {
        return Err("a name beside is not one path component");
    }
    // The root of the histories goes through a name of its move's own,
    // which no other entry of the store holds, and only between two names
    // of one directory: a change of the case of a name. A move that
    // declares no history moves no root, through no name.
    if let Some(tmp) = wire.lineage_tmp.as_deref() {
        if !declares_history(wire) {
            return Err(
                "the root of its histories goes through a name on its way while its move \
                        declares no history",
            );
        }
        if tmp != lineage_tmp_of(&wire.intent_id) {
            return Err(
                "the root of its histories goes through a name on its way that is not \
                        its move's own",
            );
        }
        let folder = wire.kind == EntryKind::Dir;
        let roots = (
            lineage_root(&wire.src, folder),
            lineage_root(&wire.dst, folder),
        );
        let together = matches!(roots, (Ok(from), Ok(to)) if folder_of(&from) == folder_of(&to));
        if !together {
            return Err(
                "the root of its histories goes through a name on its way while its two \
                        names are in two directories",
            );
        }
    }

    // Each goes through a name of its move's own, by its place, which no
    // other entry of the store holds.
    let own = |(k, alias): (usize, &AliasWire)| alias.tmp == alias_tmp_of(&wire.intent_id, k);
    if !wire.aliases.iter().enumerate().all(own) {
        return Err("an alias goes through a name on its way that is not its move's own");
    }
    if repeated(wire.aliases.iter().map(|alias| alias.to.as_str())) {
        return Err("two aliases rename store entries to one name");
    }
    // An alias under the old name of one before it would be gone by the
    // time its turn comes: a parent's renames come first.
    let after_its_parent = |(k, alias): (usize, &AliasWire)| {
        wire.aliases[..k].iter().all(|earlier| {
            !at_or_under(&alias.from, &earlier.from) && !at_or_under(&alias.to, &earlier.from)
        })
    };
    if !wire.aliases.iter().enumerate().all(after_its_parent) {
        return Err("an alias lies under the old name of an alias before it");
    }
    // Nothing a move does not carry is renamed: an alias's new name holds
    // a part the move declares, and is the old name's entry at install.
    if !wire
        .aliases
        .iter()
        .all(|alias| holds_its_parts(wire, &alias.to))
    {
        return Err(
            "an alias renames a store entry where it stands that holds no part of its move",
        );
    }

    let root = root_of(identity)?;
    let mut landed = Vec::with_capacity(lineages.len());
    for lineage in lineages {
        landed.push(match &lineage.landed {
            None => None,
            Some(image) => {
                let source = source_of(&lineage.path);
                let sealed = source.map(|source| (&source.id, source.len, &source.sha256));
                if sealed != Some((&image.id, image.len, &image.sha256)) {
                    return Err("a landed image is not what its source entry holds");
                }
                // The image is stamped as its source entry is, and the
                // shape of every source's stamp was asked above.
                let dev = source.and_then(|source| source.dev);
                Some(Landed {
                    len: image.len,
                    sha256: unhex(&image.sha256).ok_or(DIGEST)?,
                    version: image.version,
                    stamp: Stamp {
                        dev,
                        id: image.id.clone(),
                    },
                    rooted: match identity {
                        IdentityWire::Unix(unix) => dev == Some(unix.root_dev),
                        // A stamp of this shape has no volume of its own:
                        // it is on the one the record's serial number names.
                        IdentityWire::Windows(_) => true,
                    },
                    root: Some(root.clone()),
                })
            }
        });
    }

    match wire.state {
        IntentState::Open => {
            if wire.completed_at.is_some() {
                return Err("an open record has a completion time");
            }
            if landed.iter().any(|image| image.is_some() != wire.installed) {
                return Err("an open record's lineages have not landed as it is installed");
            }
        }
        IntentState::Done => {
            if !wire.installed || wire.completed_at.is_none() {
                return Err("a done record is not installed and completed");
            }
            if landed.iter().any(Option::is_none) {
                return Err("a done record has a lineage that has not landed");
            }
            let private = wire.private_leaf.is_some()
                || wire.probe_leaf.is_some()
                || wire.placeholder.is_some()
                || wire.case_spare.is_some()
                || wire.beside.is_some()
                || wire.lineage_tmp.is_some();
            if private {
                return Err("a done record names a private entry");
            }
        }
    }
    Ok(landed)
}

/// The root a record's identity names ([`RootFields`]), or why the identity
/// does not name its volume as a record of its file system does: an ext4 or
/// a btrfs volume by a file system id of two 32-bit words, one of them not
/// zero, an apfs one by a UUID and by no subvolume, an ntfs one by a volume
/// GUID. A record that leaves its volume unnamed could be matched with no
/// live root.
fn root_of(identity: &IdentityWire) -> std::result::Result<RootFields, &'static str> {
    match identity {
        IdentityWire::Unix(unix) => {
            let volume = if unix.fs == "apfs" {
                let named = unix.volume.uuid.as_ref();
                let uuid = named.ok_or("an apfs volume is named by no uuid")?;
                if !is_uuid(uuid) {
                    return Err("a uuid is not 32 lowercase hex digits in its five groups");
                }
                if unix.subvol.is_some() {
                    return Err("an apfs volume has a subvolume");
                }
                RootVolume::Uuid(uuid.clone())
            } else {
                let named = unix.volume.fsid.as_ref();
                let [low, high] = named.ok_or("an ext4 or btrfs volume is named by no fsid")?;
                let word = |word: &String| {
                    let word = decimal::parse(word).and_then(|word| u32::try_from(word).ok());
                    word.ok_or("an fsid word is not a canonical 32-bit decimal")
                };
                let words = [word(low)?, word(high)?];
                if words == [0, 0] {
                    return Err("an fsid is zero in both its words");
                }
                RootVolume::Fsid(words)
            };
            Ok(RootFields {
                fs: unix.fs.clone(),
                root_id: unix.root_ino.to_string(),
                volume,
                subvol: unix.subvol,
            })
        }
        IdentityWire::Windows(windows) => {
            if windows.volume_guid.is_empty() {
                return Err("an ntfs volume is named by no guid");
            }
            Ok(RootFields {
                fs: windows.fs.clone(),
                root_id: windows.root_id.clone(),
                volume: RootVolume::Guid {
                    guid: windows.volume_guid.clone(),
                    serial: windows.serial,
                },
                subvol: None,
            })
        }
    }
}

/// Whether one of `names` is there twice.
fn repeated<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = HashSet::new();
    !names.into_iter().all(|name| seen.insert(name))
}

fn held_of(bytes: &[u8]) -> std::result::Result<HeldMove, &'static str> {
    let wire: HeldWire = strict(bytes)?;
    if wire.format != FORMAT {
        return Err("its format is not one this reader knows");
    }
    if digest_of(&HeldValues(&wire)).as_deref() != Some(wire.sha256.as_str()) {
        return Err("its digest is not that of its values");
    }
    let embedded = encode(&wire.open).map_err(|_| "its open record cannot be encoded")?;
    let open = intent_of(&embedded)?;
    if open.is_done() {
        return Err("the record it holds is not open");
    }
    if repeated(wire.private_pending.iter().map(|debt| debt.path.as_str())) {
        return Err("a private name is owed twice");
    }
    let mut debts = Vec::with_capacity(wire.private_pending.len());
    for debt in wire.private_pending {
        let witness = debt.witness.as_ref();
        if witness.is_some_and(|stamp| stamp.number(&open.wire.src_identity).is_none()) {
            return Err("a witness is not of its identity's shape");
        }
        // A name is owed under the role, and in the folder, the open record
        // seals it for: any other is no name of this move. The record's own
        // rules make the sealed name a path spelled as it is stored, whose
        // last component has the shape its role asks.
        if sealed_name(&open.wire, debt.role).as_ref() != Some(&debt.path) {
            return Err("a private name is not the one its open record seals for its role");
        }
        debts.push(PrivateDebt {
            path: debt.path,
            role: debt.role,
            witness: debt.witness,
        });
    }
    if repeated(wire.paths.iter().map(|held| held.path.as_str())) {
        return Err("a path is held twice");
    }
    let mut paths = Vec::with_capacity(wire.paths.len());
    for held in wire.paths {
        if !is_stored(&held.path) {
            return Err("a path is not a relative path as it is stored");
        }
        if moved_to(&open.wire, &held.path).as_ref() != Some(&held.new_path) {
            return Err("a new path is not its path with the source replaced by the destination");
        }
        // A draft is recorded when its path retires, and not before.
        if held.phase == HeldPhase::Pending && held.draft.is_some() {
            return Err("a pending path records a draft");
        }
        let draft = match held.draft {
            None => None,
            Some(draft) => Some(HeldDraft {
                sha256: unhex(&draft.sha256).ok_or("a digest is not 64 lowercase hex digits")?,
                name: draft.name,
                id: draft.id,
                len: draft.len,
            }),
        };
        paths.push(HeldPath {
            path: held.path,
            new_path: held.new_path,
            phase: held.phase,
            draft,
        });
    }
    Ok(HeldMove {
        open,
        debts,
        paths,
        bytes: bytes.to_vec(),
    })
}

/// One move's record as a file under `moves/` holds it: open, or done.
///
/// A value exists only for bytes that decode strictly, so it carries those
/// exact bytes with what they say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveIntent {
    wire: IntentWire,
    /// What each of `wire.moved_lineages` landed as, in the same sequence.
    landed: Vec<Option<Landed>>,
    bytes: Vec<u8>,
}

impl MoveIntent {
    /// Private paths whose occupants still have to be proved at replay.
    pub fn private_paths(&self) -> impl Iterator<Item = String> + '_ {
        crate::move_replay::PRIVATE_ROLES
            .into_iter()
            .filter_map(|role| self.sealed(role))
    }

    /// The record's name under the editor store.
    pub(crate) fn record_path(&self) -> String {
        format!("{MOVES}/{}", record_name(self.intent_id()))
    }

    /// The move's id, 32 lowercase hex digits: its record's file is named
    /// by it.
    pub fn intent_id(&self) -> &str {
        &self.wire.intent_id
    }

    /// The move's place in the sequence its store gave its moves.
    pub fn order(&self) -> u64 {
        self.wire.order
    }

    /// The path the move takes its entry from, relative to the workspace
    /// root.
    pub fn src(&self) -> &str {
        &self.wire.src
    }

    /// The path the move takes its entry to, relative to the workspace root.
    pub fn dst(&self) -> &str {
        &self.wire.dst
    }

    /// Whether the record says the move is complete.
    pub fn is_done(&self) -> bool {
        self.wire.state == IntentState::Done
    }

    /// Whether the entry moved is a folder.
    pub fn is_folder(&self) -> bool {
        self.wire.kind == EntryKind::Dir
    }

    /// Each carried document's source, epoch and destination. The epoch
    /// stays the same while a replay installs the document's files.
    pub fn lineages(&self) -> impl Iterator<Item = (&str, &str, &str)> + '_ {
        self.wire
            .moved_lineages
            .iter()
            .map(|row| (row.path.as_str(), row.epoch.as_str(), row.new_path.as_str()))
    }

    /// The document parts retained by an open record, including files that
    /// may be between their two names. Each item gives the logical path at
    /// the source and destination, the part and its original byte length.
    pub fn history_charges(&self) -> impl Iterator<Item = (&str, &str, PartKind, u64)> + '_ {
        self.wire
            .files
            .iter()
            .filter(|part| part.part != PartKind::Scene)
            .map(|part| {
                (
                    part.path.as_str(),
                    part.new_path.as_str(),
                    part.part,
                    part.before.len,
                )
            })
    }

    /// Whether the move changes only how its entry's name is stored: the
    /// same letters in another case.
    pub(crate) fn is_case_only(&self) -> bool {
        self.wire.case_only
    }

    /// The store-relative name the root of the move's histories goes
    /// through between its name at the source and its name at the
    /// destination, where the record declares one: the move's own name in
    /// the store's `moves-tmp` directory, `moves-tmp/<intent id>-root`,
    /// outside the one directory of those two names. A done record, and
    /// the record of a move that declares no history, declare none.
    pub(crate) fn lineage_tmp(&self) -> Option<&str> {
        self.wire.lineage_tmp.as_deref()
    }

    /// Whether the move declares a history of a document: a moved lineage,
    /// or a part that is a history's record or tail. A move that declares
    /// none moves no root of histories, and its record names no name
    /// between for one.
    pub fn declares_history(&self) -> bool {
        declares_history(&self.wire)
    }

    /// The open record of the move `parts` describes, as a reader decodes
    /// the bytes a writer gives it, or why a reader would refuse them. It
    /// holds no witness of a placeholder and nothing landed, and its place
    /// in the store's sequence is zero until the store gives it one
    /// ([`MoveStore::seal_open`]). Nothing is read or written.
    pub(crate) fn open(parts: &OpenParts<'_>) -> std::result::Result<Self, &'static str> {
        let manifest = parts.manifest;
        if manifest.sources.len() != parts.sources.len() {
            return Err("its sources are not one for each file its manifest represents");
        }
        let sized = |(sha256, len): &([u8; 32], u64)| SizedHash {
            len: *len,
            sha256: hex_of(sha256),
        };
        let aliases = manifest.aliases.iter().enumerate();
        let aliases = aliases.map(|(k, alias)| AliasWire {
            from: alias.from.clone(),
            to: alias.to.clone(),
            tmp: alias_tmp_of(parts.intent_id, k),
        });
        let lineages = manifest.lineages.iter().map(|lineage| LineageWire {
            path: lineage.path.clone(),
            epoch: lineage.epoch.clone(),
            new_path: lineage.new_path.clone(),
            landed: None,
        });
        let sources = manifest.sources.iter().zip(parts.sources);
        let sources = sources.map(|(source, image)| SourceWire {
            path: source.path.clone(),
            new_path: source.new_path.clone(),
            kind: source.kind,
            state: source.state,
            dev: image.stamp.dev,
            id: image.stamp.id.clone(),
            len: image.len,
            sha256: hex_of(&image.sha256),
        });
        let files = manifest.files.iter().map(|part| PartWire {
            path: part.path.clone(),
            new_path: part.new_path.clone(),
            part: part.part,
            before: sized(&part.before),
            after: sized(&part.after),
            old_token: part.old_token.clone(),
        });
        record_of(IntentWire {
            format: FORMAT,
            intent_id: parts.intent_id.to_string(),
            order: 0,
            src: parts.src.to_string(),
            dst: parts.dst.to_string(),
            kind: if parts.folder {
                EntryKind::Dir
            } else {
                EntryKind::File
            },
            src_identity: identity_of(parts.witness)?,
            parents: ParentsWire {
                src: parts.parents.0.stamp(),
                dst: parts.parents.1.stamp(),
            },
            case_only: parts.case_only,
            private_leaf: parts.private_leaf.map(str::to_string),
            probe_leaf: parts.probe_leaf.map(str::to_string),
            placeholder: None,
            case_spare: parts.case_spare.map(|leaf| SpareWire {
                leaf: leaf.to_string(),
                witness: None,
            }),
            beside: None,
            lineage_tmp: manifest
                .lineage_tmp
                .then(|| lineage_tmp_of(parts.intent_id)),
            aliases: aliases.collect(),
            moved_lineages: lineages.collect(),
            sources: sources.collect(),
            files: files.collect(),
            installed: false,
            state: IntentState::Open,
            created_at: parts.created_at,
            completed_at: None,
            sha256: String::new(),
        })
    }

    /// This open record with the witness of its placeholder, the file
    /// numbered `placeholder`: at the spare, where the record seals one,
    /// and at the private name otherwise. Nothing is read or written.
    #[cfg(unix)]
    pub(crate) fn witnessed(
        &self,
        placeholder: FileNumber,
    ) -> std::result::Result<Self, &'static str> {
        let mut wire = self.wire.clone();
        let witness = Some(placeholder.stamp());
        match wire.case_spare.as_mut() {
            Some(spare) => spare.witness = witness,
            None => wire.placeholder = witness,
        }
        record_of(wire)
    }

    /// Select a visible name in the sealed source folder. The amended
    /// record must still pass the same checks as a record read at startup.
    pub(crate) fn with_beside(&self, leaf: String) -> std::result::Result<Self, &'static str> {
        let mut wire = self.wire.clone();
        wire.beside = Some(leaf);
        record_of(wire)
    }

    /// This open record with its spare taken as its private name: the
    /// spare's name is the private name, the spare's witness the witness
    /// of the placeholder there, and the record seals no spare. A record
    /// that seals no spare, or whose spare holds no witness, has no such
    /// form. Nothing is read or written.
    pub(crate) fn switched(&self) -> std::result::Result<Self, &'static str> {
        let mut wire = self.wire.clone();
        let Some(spare) = wire.case_spare.take() else {
            return Err("its record seals no spare");
        };
        if spare.witness.is_none() {
            return Err("its record witnesses no placeholder at its spare");
        }
        wire.private_leaf = Some(spare.leaf);
        wire.placeholder = spare.witness;
        record_of(wire)
    }

    /// The length in bytes of the longest record the steps of this move
    /// can write, with `sources` as what its represented files are sealed
    /// as, one for each source of the record in their sequence: the longest
    /// of its open record with every lineage landed, its done record, and
    /// a held envelope of that open record that holds every represented
    /// path with a draft and owes every private name. Each is encoded once
    /// to be measured. What is not known yet is taken at its widest: the
    /// place in the sequence, the times, each version and each witness as
    /// the longest number, each draft named as its path's last component.
    pub(crate) fn longest_record(
        &self,
        sources: &[SourceImage],
    ) -> std::result::Result<u64, &'static str> {
        const ENCODING: &str = "it cannot be encoded";
        const WIDEST: u64 = u64::MAX;
        let mut full = self.wire.clone();
        if full.sources.len() != sources.len() {
            return Err("its sources are not one for each file it represents");
        }
        for (source, image) in full.sources.iter_mut().zip(sources) {
            source.dev = image.stamp.dev;
            source.id = image.stamp.id.clone();
            source.len = image.len;
            source.sha256 = hex_of(&image.sha256);
        }
        (full.order, full.created_at, full.installed) = (WIDEST, WIDEST, true);
        // The widest of the sixteen recovery names ends in " copy 16".
        // Its extension, including any JSON escapes, stays with the leaf.
        if full.private_leaf.is_some() {
            let leaf = full.src.rsplit('/').next().unwrap_or(&full.src);
            full.beside = Some(format!("{leaf} copy 16"));
        }
        let witness = match &full.src_identity {
            IdentityWire::Unix(_) => Stamp {
                dev: Some(WIDEST),
                id: WIDEST.to_string(),
            },
            IdentityWire::Windows(_) => Stamp {
                dev: None,
                id: hex_of(&[u8::MAX; 16]),
            },
        };
        match full.case_spare.as_mut() {
            Some(spare) => spare.witness = Some(witness.clone()),
            None if full.private_leaf.is_some() => full.placeholder = Some(witness.clone()),
            None => {}
        }
        let IntentWire {
            sources: sealed,
            moved_lineages,
            ..
        } = &mut full;
        for lineage in moved_lineages {
            let found = sealed.binary_search_by(|source| source.path.cmp(&lineage.path));
            let Some(source) = found.ok().and_then(|at| sealed.get(at)) else {
                return Err("a moved lineage has no source");
            };
            lineage.landed = Some(LandedWire {
                id: source.id.clone(),
                len: source.len,
                sha256: source.sha256.clone(),
                version: Some(WIDEST),
            });
        }
        let length = |bytes: Vec<u8>| u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let open = length(encode(&full).map_err(|_| ENCODING)?);

        let roles = [
            PrivateRole::PrivateLeaf,
            PrivateRole::ProbeLeaf,
            PrivateRole::CaseSpare,
        ];
        let debts = roles.into_iter().filter_map(|role| {
            Some(DebtWire {
                path: sealed_name(&full, role)?,
                role,
                witness: Some(witness.clone()),
            })
        });
        let paths = full.sources.iter().map(|source| HeldPathWire {
            path: source.path.clone(),
            new_path: source.new_path.clone(),
            phase: HeldPhase::Retiring,
            draft: Some(DraftWire {
                name: source.path.rsplit('/').next().unwrap_or("").to_string(),
                id: hex_of(&[0; 16]),
                len: WIDEST,
                sha256: hex_of(&[0; 32]),
            }),
        });
        let held = HeldWire {
            format: FORMAT,
            private_pending: debts.collect(),
            paths: paths.collect(),
            sha256: hex_of(&[0; 32]),
            open: full,
        };
        let envelope = length(encode(&held).map_err(|_| ENCODING)?);

        let mut done = held.open;
        (done.state, done.completed_at) = (IntentState::Done, Some(WIDEST));
        (done.files, done.aliases) = (Vec::new(), Vec::new());
        (done.private_leaf, done.probe_leaf, done.beside) = (None, None, None);
        (done.placeholder, done.case_spare, done.lineage_tmp) = (None, None, None);
        let done = length(encode(&done).map_err(|_| ENCODING)?);
        Ok(open.max(done).max(envelope))
    }

    /// The path of the private name this record seals for `role`, relative
    /// to the workspace root: in the folder of the source, or of the
    /// destination for the probe. `None` where it seals none.
    pub(crate) fn sealed(&self, role: PrivateRole) -> Option<String> {
        sealed_name(&self.wire, role)
    }

    /// The whole number of the placeholder this record witnesses at the
    /// name it seals for `role`: at the private name or at the spare.
    /// `None` where it witnesses none there.
    pub(crate) fn witness(&self, role: PrivateRole) -> Option<FileNumber> {
        let spare = self.wire.case_spare.as_ref();
        let stamp = match role {
            PrivateRole::PrivateLeaf => self.wire.placeholder.as_ref(),
            PrivateRole::CaseSpare => spare.and_then(|spare| spare.witness.as_ref()),
            PrivateRole::ProbeLeaf | PrivateRole::Beside => None,
        };
        stamp?.number(&self.wire.src_identity)
    }

    /// The whole number of the entry this record moves, as the record
    /// names it at its source.
    pub(crate) fn entry(&self) -> Option<FileNumber> {
        match &self.wire.src_identity {
            IdentityWire::Unix(unix) => Some(FileNumber::unix(unix.dev, unix.ino)),
            IdentityWire::Windows(windows) => Some(FileNumber::from_id_info(
                windows.serial,
                unhex(&windows.id)?,
            )),
        }
    }

    /// The whole numbers of the two folders this record seals: the one
    /// that holds the source's name, then the one that holds the
    /// destination's.
    pub(crate) fn parents(&self) -> Option<(FileNumber, FileNumber)> {
        let (identity, parents) = (&self.wire.src_identity, &self.wire.parents);
        Some((parents.src.number(identity)?, parents.dst.number(identity)?))
    }

    /// The entry this record moves, as the record witnesses it: the root
    /// it was written under, by what names that root in a record and by
    /// the root directory's whole number as recorded, and the entry's whole
    /// number as recorded ([`MoveWitness`]). Every number carries the
    /// device the record was written with. `None` only for an identity no
    /// decoded record holds.
    pub(crate) fn source_witness(&self) -> Option<MoveWitness> {
        let identity = &self.wire.src_identity;
        let root_number = match identity {
            IdentityWire::Unix(unix) => FileNumber::unix(unix.root_dev, unix.root_ino),
            IdentityWire::Windows(windows) => {
                FileNumber::from_id_info(windows.serial, unhex(&windows.root_id)?)
            }
        };
        Some(MoveWitness {
            root: root_of(identity).ok()?,
            root_number,
            entry: self.entry()?,
        })
    }

    /// Whether this open record is a reservation: the record of a regular
    /// file, of the Unix shape, that witnesses no placeholder at its
    /// private name and none at its spare where it seals one. Its move
    /// reserved its private names and moved nothing: no placeholder it
    /// made is proved its own, and its entry was never taken from its
    /// source.
    pub(crate) fn is_reservation(&self) -> bool {
        let unix = matches!(self.wire.src_identity, IdentityWire::Unix(_));
        let spare = self.wire.case_spare.as_ref();
        unix && !self.is_folder()
            && self.wire.placeholder.is_none()
            && spare.is_none_or(|spare| spare.witness.is_none())
    }

    /// The paths a held envelope of this record holds where nothing is
    /// decided for them, each pending with no draft: every moved lineage's
    /// document, then every other recovery record the move carries. A
    /// document written before histories can still have outstanding text.
    pub(crate) fn pending_paths(&self) -> Vec<HeldPath> {
        let wire = &self.wire;
        let lineages = wire.moved_lineages.iter();
        let lineages = lineages.map(|lineage| (&lineage.path, &lineage.new_path));
        let others = wire.files.iter().filter(|part| {
            part.part == PartKind::Scene
                || part.part == PartKind::Document
                    && wire
                        .moved_lineages
                        .binary_search_by(|row| row.path.cmp(&part.path))
                        .is_err()
        });
        let others = others.map(|part| (&part.path, &part.new_path));
        lineages
            .chain(others)
            .map(|(path, new_path)| HeldPath {
                path: path.clone(),
                new_path: new_path.clone(),
                phase: HeldPhase::Pending,
                draft: None,
            })
            .collect()
    }

    /// Whether the record says every history the move carries landed: the
    /// installed switch.
    pub(crate) fn is_installed(&self) -> bool {
        self.wire.installed
    }

    /// The store entries the move renames where they stand, in the
    /// record's sequence: each one's name before the move, its name after
    /// it, and the move's own name it goes through between the two.
    pub(crate) fn aliases(&self) -> impl Iterator<Item = (&str, &str, &str)> + '_ {
        let aliases = self.wire.aliases.iter();
        aliases.map(|alias| (alias.from.as_str(), alias.to.as_str(), alias.tmp.as_str()))
    }

    /// The name the entry the alias at place `k` renames had before the
    /// move, where it stands once the root of the histories and the
    /// aliases before it were moved: for a file the move carries, its old
    /// name ([`part_rel`]); for a directory above it, the destination's
    /// name in that tree replaced by the source's; under the root of the
    /// histories, which moved whole, the new name itself. `None` for an
    /// alias that holds no part of the move, which no record holds.
    pub(crate) fn alias_origin(&self, k: usize) -> Option<String> {
        let wire = &self.wire;
        let alias = wire.aliases.get(k)?;
        let origin = wire.files.iter().find_map(|part| {
            let new = part_rel(&part.new_path, part.part).ok()?;
            if !at_or_under(&new, &alias.to) {
                return None;
            }
            match records_tree(part.part) {
                Some(_) if new == alias.to => part_rel(&part.path, part.part).ok(),
                Some(tree) => {
                    let rest = alias.to.strip_prefix(&format!("{tree}/{}", wire.dst))?;
                    Some(format!("{tree}/{}{rest}", wire.src))
                }
                None => Some(alias.to.clone()),
            }
        });
        let mut origin = origin?;
        for earlier in &wire.aliases[..k] {
            if at_or_under(&origin, &earlier.from) {
                origin = format!("{}{}", earlier.to, &origin[earlier.from.len()..]);
            }
        }
        Some(origin)
    }

    /// Whether the store-relative `name` is an alias's new name or lies
    /// under one, by whole components: a file the move carries there is
    /// carried by that alias's renames, never created or removed by name.
    pub(crate) fn carries(&self, name: &str) -> bool {
        let mut aliases = self.wire.aliases.iter();
        aliases.any(|alias| at_or_under(name, &alias.to))
    }

    /// The files of the store the move carries, in the record's sequence
    /// ([`RecordedPart`]).
    pub(crate) fn parts(&self) -> impl Iterator<Item = RecordedPart<'_>> + '_ {
        self.wire
            .files
            .iter()
            .map(|part| RecordedPart { wire: part })
    }

    /// The files the move represents, in the record's sequence: each one's
    /// path, its path at the destination, and the image the record seals
    /// it as, as a vouched image is ([`Landed`]); `None` for an image the
    /// record's identity cannot name, which no decoded record holds.
    pub fn sources(&self) -> impl Iterator<Item = (&str, &str, Option<Landed>)> + '_ {
        let identity = &self.wire.src_identity;
        let root = root_of(identity).ok();
        self.wire.sources.iter().map(move |source| {
            let image = unhex(&source.sha256).map(|sha256| Landed {
                len: source.len,
                sha256,
                version: None,
                stamp: Stamp {
                    dev: source.dev,
                    id: source.id.clone(),
                },
                rooted: match identity {
                    IdentityWire::Unix(unix) => source.dev == Some(unix.root_dev),
                    IdentityWire::Windows(_) => true,
                },
                root: root.clone(),
            });
            (source.path.as_str(), source.new_path.as_str(), image)
        })
    }

    /// This open record with the installed switch: every moved lineage
    /// landed as its `sources` entry seals it, by its number, its length
    /// and its digest, with the version `versions` gives its path, `None`
    /// included. A lineage whose path `versions` has no entry for has no
    /// such record. Nothing is read or written.
    pub(crate) fn installed(
        &self,
        versions: &HashMap<String, Option<u64>>,
    ) -> std::result::Result<Self, &'static str> {
        let mut wire = self.wire.clone();
        let IntentWire {
            sources,
            moved_lineages,
            ..
        } = &mut wire;
        for lineage in moved_lineages {
            let Some(version) = versions.get(&lineage.path) else {
                return Err("no version is given for a moved lineage");
            };
            let found = sources.binary_search_by(|source| source.path.cmp(&lineage.path));
            let Some(source) = found.ok().and_then(|at| sources.get(at)) else {
                return Err("a moved lineage has no source");
            };
            lineage.landed = Some(LandedWire {
                id: source.id.clone(),
                len: source.len,
                sha256: source.sha256.clone(),
                version: *version,
            });
        }
        wire.installed = true;
        record_of(wire)
    }

    /// This installed record done, completed at `completed_at`, in
    /// milliseconds since the Unix epoch: the files and the aliases it
    /// carried and every private name dropped, its lineages and sources
    /// kept. Nothing is read or written.
    pub(crate) fn done(&self, completed_at: u64) -> std::result::Result<Self, &'static str> {
        let mut wire = self.wire.clone();
        (wire.state, wire.completed_at) = (IntentState::Done, Some(completed_at));
        (wire.files, wire.aliases) = (Vec::new(), Vec::new());
        (wire.private_leaf, wire.probe_leaf, wire.beside) = (None, None, None);
        (wire.placeholder, wire.case_spare, wire.lineage_tmp) = (None, None, None);
        record_of(wire)
    }
}

/// One file of the store a move record carries ([`MoveIntent::parts`]).
pub(crate) struct RecordedPart<'a> {
    wire: &'a PartWire,
}

impl<'a> RecordedPart<'a> {
    /// The path of the document or drawing the file belongs to.
    pub(crate) fn path(&self) -> &'a str {
        &self.wire.path
    }

    /// That path at the destination.
    pub(crate) fn new_path(&self) -> &'a str {
        &self.wire.new_path
    }

    /// Which file of the store it is.
    pub(crate) fn part(&self) -> PartKind {
        self.wire.part
    }

    /// The path the file records as its own, as the file spells it, where
    /// the move rewrites it.
    pub(crate) fn old_token(&self) -> Option<&'a str> {
        self.wire.old_token.as_deref()
    }

    /// Whether `bytes` are the file's image before the move: its length and
    /// its digest.
    pub(crate) fn is_before(&self, bytes: &[u8]) -> bool {
        is_image(&self.wire.before, bytes)
    }

    /// Whether `bytes` are the file's image after the move.
    pub(crate) fn is_after(&self, bytes: &[u8]) -> bool {
        is_image(&self.wire.after, bytes)
    }
}

/// Whether `bytes` have the length and the digest `image` records.
fn is_image(image: &SizedHash, bytes: &[u8]) -> bool {
    u64::try_from(bytes.len()).is_ok_and(|len| len == image.len)
        && hex_of(&Sha256::digest(bytes)) == image.sha256
}

/// What a move seals in its open record, for [`MoveIntent::open`]: the
/// move's id, its two paths relative to the workspace root as they are
/// stored, whether its entry is a folder and whether it changes only the
/// stored case of the entry's name, the entry as its plan witnessed it,
/// the whole numbers of the folder of the source and of the folder of the
/// destination, the private names reserved for it, the manifest of what it
/// carries, what each file the manifest represents is sealed as, in the
/// manifest's sequence, and when it is sealed, in milliseconds since the
/// Unix epoch.
pub(crate) struct OpenParts<'a> {
    pub(crate) intent_id: &'a str,
    pub(crate) src: &'a str,
    pub(crate) dst: &'a str,
    pub(crate) folder: bool,
    pub(crate) case_only: bool,
    pub(crate) witness: &'a MoveWitness,
    pub(crate) parents: (FileNumber, FileNumber),
    pub(crate) private_leaf: Option<&'a str>,
    pub(crate) probe_leaf: Option<&'a str>,
    pub(crate) case_spare: Option<&'a str>,
    pub(crate) manifest: &'a MoveManifest,
    pub(crate) sources: &'a [SourceImage],
    pub(crate) created_at: u64,
}

/// A file a move represents as its record seals it: the file's number, as
/// a record spells one, its length in bytes and the SHA-256 of its bytes.
#[derive(Clone, Debug)]
pub(crate) struct SourceImage {
    pub(crate) stamp: Stamp,
    pub(crate) len: u64,
    pub(crate) sha256: [u8; 32],
}

/// A file a move landed, as its record vouches for it: how long it is, what
/// it holds, and which version of its document's history those bytes are.
/// It also keeps which entry of which workspace root the record says the
/// file was, which an observation of the file's path compares with the live
/// file ([`Observed::against`](crate::Observed::against)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    len: u64,
    sha256: [u8; 32],
    version: Option<u64>,
    /// The file's number as the record spells it.
    pub(crate) stamp: Stamp,
    /// Whether the record puts the file on the device of its own root. An
    /// image that is not proves no live file.
    pub(crate) rooted: bool,
    /// The root the record was written under, which a record always names.
    /// `None` only for a file an observation read on a volume no record can
    /// name, which no live root matches.
    pub(crate) root: Option<RootFields>,
}

impl Landed {
    /// The device and file id in the move's recorded domain. The device is
    /// absent for Windows, whose volume serial belongs to the root.
    pub fn stamp(&self) -> (Option<u64>, &str) {
        (self.stamp.dev, &self.stamp.id)
    }

    /// A verified successor of this image on the same root. Keep the
    /// device of the original record, which can differ after a restart.
    pub fn renewed(&self, id: &str, len: &str, sha256: &str) -> Option<Self> {
        match self.stamp.dev {
            Some(_) => {
                decimal::parse(id)?;
            }
            None => {
                unhex::<16>(id)?;
            }
        }
        Some(Self::read(
            decimal::parse(len)?,
            unhex(sha256)?,
            Stamp {
                dev: self.stamp.dev,
                id: id.to_owned(),
            },
            self.rooted,
            self.root.clone(),
        ))
    }

    /// The file's length in bytes.
    pub fn size(&self) -> u64 {
        self.len
    }

    /// The SHA-256 of the file's bytes.
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// The version of the document's history the bytes equal, or `None`
    /// where they equal none.
    pub fn version(&self) -> Option<u64> {
        self.version
    }

    /// A file as an observation just read it, which no record vouches for:
    /// `len` bytes with the digest `sha256`, of no version, with the number
    /// and the root the observation found it under.
    pub(crate) fn read(
        len: u64,
        sha256: [u8; 32],
        stamp: Stamp,
        rooted: bool,
        root: Option<RootFields>,
    ) -> Self {
        Self {
            len,
            sha256,
            version: None,
            stamp,
            rooted,
            root,
        }
    }
}

/// What a done move did, from its record: where it took its entry, when it
/// completed, and where each document history under the entry went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoneMapping {
    order: u64,
    intent_id: String,
    src: String,
    dst: String,
    completed_at: u64,
    lineages: Vec<MovedHistory>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MovedHistory {
    path: String,
    new_path: String,
    epoch: String,
    landed: Landed,
}

impl DoneMapping {
    /// The durable order of this move, independent of clock changes.
    pub fn order(&self) -> u64 {
        self.order
    }

    /// The mapping of the done record `done`; `None` for a record that is
    /// not done.
    pub(crate) fn of(done: &MoveIntent) -> Option<Self> {
        if !done.is_done() {
            return None;
        }
        let histories = done.wire.moved_lineages.iter().zip(&done.landed);
        let lineages = histories
            .map(|(lineage, landed)| {
                Some(MovedHistory {
                    path: lineage.path.clone(),
                    new_path: lineage.new_path.clone(),
                    epoch: lineage.epoch.clone(),
                    landed: landed.clone()?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            order: done.order(),
            intent_id: done.wire.intent_id.clone(),
            src: done.wire.src.clone(),
            dst: done.wire.dst.clone(),
            completed_at: done.wire.completed_at?,
            lineages,
        })
    }

    /// The move's id.
    pub fn intent_id(&self) -> &str {
        &self.intent_id
    }

    /// The path the move took its entry from, relative to the workspace
    /// root.
    pub fn src(&self) -> &str {
        &self.src
    }

    /// The path the move took its entry to, relative to the workspace root.
    pub fn dst(&self) -> &str {
        &self.dst
    }

    /// When the move completed, in milliseconds since the Unix epoch, UTC.
    pub fn completed_at(&self) -> u64 {
        self.completed_at
    }

    /// Each document history the move carried, sorted by its old path: the
    /// document's old path, its new path, the history's epoch, and the file
    /// the move landed at the new path.
    pub fn lineages(&self) -> impl Iterator<Item = (&str, &str, &str, &Landed)> + '_ {
        self.lineages.iter().map(|history| {
            (
                history.path.as_str(),
                history.new_path.as_str(),
                history.epoch.as_str(),
                &history.landed,
            )
        })
    }
}

/// A held envelope as a file under `moves-held/` holds it: an open record,
/// the paths held for it and the private names it still owes a look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldMove {
    open: MoveIntent,
    debts: Vec<PrivateDebt>,
    paths: Vec<HeldPath>,
    bytes: Vec<u8>,
}

impl HeldMove {
    /// The envelope's name under the editor store.
    pub(crate) fn record_path(&self) -> String {
        format!("{MOVES_HELD}/{}", record_name(self.intent_id()))
    }

    /// The id of the move held: the envelope's file is named by it.
    pub fn intent_id(&self) -> &str {
        self.open.intent_id()
    }

    /// The open record the envelope holds.
    pub fn open(&self) -> &MoveIntent {
        &self.open
    }

    /// The paths held, each with how far its release has come.
    pub fn paths(&self) -> &[HeldPath] {
        &self.paths
    }

    /// The editor and outstanding state sealed for this source path.
    pub fn source(&self, path: &str) -> Option<(SourceKind, SourceState)> {
        let sources = &self.open.wire.sources;
        let at = sources
            .binary_search_by(|row| row.path.as_str().cmp(path))
            .ok()?;
        Some((sources[at].kind, sources[at].state))
    }

    /// The private names the move left that are not yet accounted for.
    pub fn debts(&self) -> &[PrivateDebt] {
        &self.debts
    }

    /// The name beside the source that the record says the moved entry was
    /// put under, when its own name was taken.
    pub fn beside(&self) -> Option<&str> {
        self.open.wire.beside.as_deref()
    }
}

/// One path a held envelope holds. An envelope holds a path once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldPath {
    /// The path at the move's source, relative to the workspace root.
    pub path: String,
    /// The same file's path at the move's destination.
    pub new_path: String,
    /// How far the path's release has come.
    pub phase: HeldPhase,
    /// The draft the path's unsaved text was kept as, once it is: recorded
    /// when the path retires, so a pending path records none.
    pub draft: Option<HeldDraft>,
}

/// How far the release of a held path has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeldPhase {
    /// Nothing is decided for the path.
    Pending,
    /// The path's state is being retired.
    Retiring,
    /// The path is free.
    Released,
}

/// The draft a held path's unsaved text was kept as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldDraft {
    /// The draft's name.
    pub name: String,
    /// The draft's id.
    pub id: String,
    /// The length in bytes of the text kept.
    pub len: u64,
    /// The SHA-256 of the text kept.
    pub sha256: [u8; 32],
}

/// A private name a move left behind and has not accounted for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateDebt {
    path: String,
    role: PrivateRole,
    witness: Option<Stamp>,
}

impl PrivateDebt {
    /// A debt for the name at `path`, relative to the workspace root, whose
    /// occupant nothing proves to be the move's own. An envelope holds it
    /// only where `path` is the name the move's open record seals for
    /// `role`: in the folder of the move's source, or of its destination
    /// for the probe.
    pub fn unproved(path: String, role: PrivateRole) -> Self {
        Self {
            path,
            role,
            witness: None,
        }
    }

    /// The private name's path, relative to the workspace root.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// What the move used the name for.
    pub fn role(&self) -> PrivateRole {
        self.role
    }

    /// Whether the record holds the file number of the entry the move put
    /// at the name.
    pub fn is_witnessed(&self) -> bool {
        self.witness.is_some()
    }

    pub(crate) fn witness(&self) -> Option<&Stamp> {
        self.witness.as_ref()
    }
}

/// What a move uses a private name for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivateRole {
    /// The hidden name the moved entry takes on its way.
    PrivateLeaf,
    /// The hidden name that proves the destination can take the entry.
    ProbeLeaf,
    /// The hidden name a change of case goes through.
    CaseSpare,
    /// The visible name beside the source an entry is put back under when
    /// its own name is taken.
    Beside,
}

/// What [`MoveStore::open_intents`] found of moves that are not done.
#[derive(Debug, Default)]
pub struct OpenIntents {
    /// Every open record found, proved or not: an open record decides
    /// nothing, and its move is unfinished either way.
    pub intents: Vec<MoveIntent>,
    /// Every held envelope the call proved durable under its name.
    pub held: Vec<HeldMove>,
    /// The open record of each held envelope, and each done record, that
    /// the call could not prove: its paths are unsettled and nothing may be
    /// decided from it.
    pub uncertain: Vec<MoveIntent>,
    /// The store-relative name of each file that is no record or could not
    /// be read, and of each directory (`moves/`, `moves-held/`) that could
    /// not be listed whole.
    pub unproved: Vec<String>,
}

/// Everything one pass over the two record directories read, each list
/// sorted by file name.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub(crate) opens: Vec<MoveIntent>,
    pub(crate) dones: Vec<MoveIntent>,
    pub(crate) held: Vec<HeldMove>,
    /// The store-relative name of each file that is malformed or could not
    /// be read, and of each directory that could not be listed whole, with
    /// its trailing `/`.
    pub(crate) unreadable: Vec<String>,
}

/// What one file of a record directory holds.
enum Found {
    Intent(MoveIntent),
    Held(HeldMove),
}

/// The name of the file that holds the record of the move `intent_id`.
fn record_name(intent_id: &str) -> String {
    format!("{intent_id}.json")
}

/// Whether `name` has the shape of a record's file name: an id and `.json`.
fn is_record_name(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(is_id)
}

/// Read every record of `store`'s two record directories. It makes nothing,
/// removes nothing, syncs nothing and proves nothing.
///
/// A directory that is absent holds no record, and one that cannot be
/// listed whole is named unreadable with nothing of it read. In a directory
/// that lists, a name the atomic writer gives its temporaries is never
/// opened and never reported: a write that was cut short leaves a whole
/// record under such a name, and it is none. Every other entry must be
/// named for an intent and hold, in a regular file within the bound of a
/// record, the record of that very intent, so no intent is read under two
/// names; anything else is named unreadable. A name that holds nothing by
/// the time it is read is no record.
pub(crate) fn scan_in(store: &SidecarStore) -> Scan {
    let mut scan = Scan::default();
    for dir in [MOVES, MOVES_HELD] {
        let mut names = match store.names_in(dir) {
            Ok(Some(names)) => names,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(dir, %error, "a directory of move records cannot be listed");
                scan.unreadable.push(format!("{dir}/"));
                continue;
            }
        };
        names.sort_unstable();
        for name in names {
            read_record(store, dir, &name, &mut scan);
        }
    }
    scan
}

/// Read the file `name` of the record directory `dir` of `store` into
/// `scan`, by the rules [`scan_in`] reads each file of a listing by: a name
/// in the atomic writer's temporary grammar is never opened and never
/// reported, a name that holds nothing is no record, and anything at any
/// other name that is not the record of the very intent the name is for
/// is named unreadable.
fn read_record(store: &SidecarStore, dir: &str, name: &str, scan: &mut Scan) {
    if fs_ops::is_made_temp_name(name) {
        return;
    }
    let rel = format!("{dir}/{name}");
    let decoded = if !is_record_name(name) {
        Decoded::Malformed("its name is not that of a record")
    } else {
        match store.read_strict(&rel, RECOVERY_RECORD_LIMIT) {
            Ok(StrictRead::Bytes(bytes)) if dir == MOVES => decode(&bytes).map(Found::Intent),
            Ok(StrictRead::Bytes(bytes)) => decode_held(&bytes).map(Found::Held),
            Ok(StrictRead::Absent) => return,
            Ok(StrictRead::NotRegular(_)) => Decoded::Malformed("it is not a regular file"),
            Ok(StrictRead::OverBound { .. }) => {
                Decoded::Malformed("it is longer than a record may be")
            }
            Err(error) => {
                tracing::warn!(file = rel, %error, "a move record cannot be read");
                scan.unreadable.push(rel);
                return;
            }
        }
    };
    let found = match decoded {
        Decoded::Record(found) => found,
        Decoded::Malformed(why) => {
            tracing::warn!(
                file = rel,
                why,
                "a file among the move records is no record"
            );
            scan.unreadable.push(rel);
            return;
        }
    };
    let named_for = match &found {
        Found::Intent(intent) => intent.intent_id(),
        Found::Held(held) => held.intent_id(),
    };
    if record_name(named_for) != name {
        tracing::warn!(file = rel, "a move record is not named for its intent");
        scan.unreadable.push(rel);
        return;
    }
    match found {
        Found::Intent(intent) if intent.is_done() => scan.dones.push(intent),
        Found::Intent(intent) => scan.opens.push(intent),
        Found::Held(held) => scan.held.push(held),
    }
}

/// What in `store` stands for a move that is not done, by store-relative
/// name: each open record, held envelope and parked entry, and then
/// what could not be read.
pub(crate) fn unresolved_in(store: &SidecarStore) -> (Vec<String>, Vec<String>) {
    scan_in(store).unresolved(store)
}

impl Scan {
    /// Name the unfinished moves this scan found and any entry parked
    /// between two renames, even one whose record is missing. A parked
    /// history can be a directory, so a listing of files alone is unsafe.
    pub(crate) fn unresolved(self, store: &SidecarStore) -> (Vec<String>, Vec<String>) {
        let mut records: Vec<_> = self
            .opens
            .iter()
            .map(MoveIntent::record_path)
            .chain(self.held.iter().map(HeldMove::record_path))
            .collect();
        let mut unreadable = self.unreadable;
        match store.names_in(MOVES_TMP) {
            Ok(Some(mut names)) => {
                names.sort_unstable();
                records.extend(names.into_iter().map(|name| format!("{MOVES_TMP}/{name}")));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "the directory of parked move entries cannot be listed");
                unreadable.push(format!("{MOVES_TMP}/"));
            }
        }
        (records, unreadable)
    }
}

/// How long a done record is kept after its move completed.
const DONE_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Whether a done record whose move completed at `completed_at` is past its
/// keeping time at `now`, both in milliseconds since the Unix epoch.
fn past_keeping(completed_at: u64, now: u128) -> bool {
    // A completion ahead of the clock has no age: the clock went back, and
    // nothing then says how long ago the move completed.
    let age = now.checked_sub(u128::from(completed_at));
    age.is_some_and(|age| age >= DONE_KEPT.as_millis())
}

/// `bytes` as lowercase hex digits, the spelling [`unhex`] reads.
fn hex_of(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The held envelope that holds `open` with `paths` and `debts`, carrying
/// the exact bytes its file spells it in, or why there is none. The value
/// is what a reader decodes from those bytes, so every rule a reader asks
/// of an envelope is asked here before one is written: the record held is
/// open, each private name is the one that record seals for its role, each
/// path held is the moved entry's or one under it with the new path the
/// move gives it, and the whole is within the bound of a record. No path is
/// held twice and no private name owed twice, and a pending path records no
/// draft.
fn envelope_of(
    open: &MoveIntent,
    paths: &[HeldPath],
    debts: &[PrivateDebt],
) -> std::result::Result<HeldMove, &'static str> {
    const ENCODING: &str = "it cannot be encoded";
    let private_pending = debts
        .iter()
        .map(|debt| DebtWire {
            path: debt.path.clone(),
            role: debt.role,
            witness: debt.witness.clone(),
        })
        .collect();
    let paths = paths
        .iter()
        .map(|held| HeldPathWire {
            path: held.path.clone(),
            new_path: held.new_path.clone(),
            phase: held.phase,
            draft: held.draft.as_ref().map(|draft| DraftWire {
                name: draft.name.clone(),
                id: draft.id.clone(),
                len: draft.len,
                sha256: hex_of(&draft.sha256),
            }),
        })
        .collect();
    let mut wire = HeldWire {
        format: FORMAT,
        open: open.wire.clone(),
        private_pending,
        paths,
        sha256: String::new(),
    };
    wire.sha256 = digest_of(&HeldValues(&wire)).ok_or(ENCODING)?;
    held_of(&encode(&wire).map_err(|_| ENCODING)?)
}

/// The answer of a write or a removal that settled the record at `rel`,
/// once its point was named to the test observers: `done`, or the
/// observer's failure, after which the caller may not go on as if the
/// record were settled.
fn settled<T>(point: std::io::Result<()>, rel: &str, done: T) -> Outcome<T> {
    match point {
        Ok(()) => Outcome::Done(done),
        Err(error) => Outcome::Unknown(ChanError::io_with_context(
            error,
            format!("after the move record {rel} was settled"),
        )),
    }
}

/// What is remembered of one record: the SHA-256 of its bytes, and the file
/// that held them.
type Remembered = ([u8; 32], crate::sidecar_store::ProvedFile);

/// What a [`MoveStore`] remembers, under its mutex. The mutex guards this
/// value alone and is never held across a call that touches a file.
#[derive(Default)]
struct StoreState {
    /// The records this value knows to be on stable storage, by
    /// store-relative name, each with the SHA-256 of the exact bytes known
    /// there and the file that held them: bytes one of its own writes
    /// brought to `Done` and read back, or a barrier of its own proved. An
    /// entry is a fact about that one file, and counts only where its name
    /// is found to hold that very file, unchanged, when it is asked
    /// ([`MoveStore::remembers`]). A name leaves before a removal or a
    /// replacement of its record is tried, which keeps the memory small;
    /// no proof rests on it. An entry can still outlast its record, where a
    /// scan that found none at the name ends after the record's removal
    /// and remembers what it proved before; such an entry never counts,
    /// since its name no longer holds its file. A write's entry, and that
    /// of a barrier its record's owner asked for, take the place of what
    /// was remembered at the name. The proof of a scan, which holds no
    /// move, is remembered only where the name's entry is still what it
    /// was when the scan's barriers began, so that it never takes the
    /// place of what a write left meanwhile.
    proved: HashMap<String, Remembered>,
    /// The moves, by intent id, whose records a call of this value is
    /// changing now ([`Claim`]).
    writing: HashSet<String>,
    /// The largest place in the sequence of the store's moves that this
    /// value knows to be taken: by a record a scan read, or by a move it
    /// sealed itself. `None` while it knows of none. A move is sealed one
    /// above it, and it only ever rises ([`MoveStore::merge`]).
    issued: Option<u64>,
    /// Every private name this value knows a move to hold, as the one path
    /// component it is: those of the records a scan read and those of each
    /// move it sealed itself. No plan reserves one of them, and none ever
    /// leaves ([`MoveStore::merge`]).
    pending: HashSet<String>,
    /// Whether a scan that read every record of the store was merged into
    /// `issued` and `pending`.
    merged: bool,
}

/// One value's hold on a move, by its intent id, in the store's set of the
/// moves a value of this process owns ([`MoveStore::own`]): while it lives
/// no other value is given that move. It is memory alone: dropping it
/// takes the id out of the set and touches no file.
#[derive(Debug)]
pub(crate) struct LiveOwner {
    live: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl LiveOwner {
    /// Whether this hold is in the set of `store`, the very value it was
    /// taken from ([`MoveStore::own`]). It compares the two sets by
    /// identity and touches no file.
    pub(crate) fn is_of(&self, store: &MoveStore) -> bool {
        Arc::ptr_eq(&self.live, &store.live)
    }
}

impl Drop for LiveOwner {
    fn drop(&mut self) {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.remove(&self.id);
    }
}

/// What the name of a move's record holds, against the records of that
/// move its owner holds ([`MoveStore::standing`]).
pub(crate) enum Standing<'a> {
    /// Nothing.
    Absent,
    /// Exactly the bytes of this one of its owner's records.
    Holds(&'a MoveIntent),
    /// Anything else: a record of other bytes, or what is no record.
    Other,
}

/// A fresh id for a move: 32 lowercase hex digits, the first 16 bytes of
/// the SHA-256 of the clock in nanoseconds, the process id, a counter of
/// this process and what two fresh randomly keyed hashers answer. It is no
/// secret, and nothing but the exclusive create of its record makes it one
/// move's alone.
pub(crate) fn mint_id() -> String {
    use std::hash::{BuildHasher, Hasher};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut digest = Sha256::new();
    digest.update(nanos.to_le_bytes());
    digest.update(std::process::id().to_le_bytes());
    digest.update(NEXT_ID.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    for _ in 0..2 {
        let keyed = std::collections::hash_map::RandomState::new().build_hasher();
        digest.update(keyed.finish().to_le_bytes());
    }
    hex_of(&digest.finalize()[..16])
}

/// One call's hold on the records of one move, `moves/<intent id>.json` and
/// `moves-held/<intent id>.json`, in its [`MoveStore`]: while the value
/// lives no other call of that store changes or removes either. It is taken
/// by try and never waited for ([`MoveStore::claim`]), and it is memory
/// alone: dropping it takes the move's id out of the store's set and
/// touches no file.
struct Claim<'s> {
    store: &'s MoveStore,
    intent_id: String,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.store.state().writing.remove(&self.intent_id);
    }
}

/// The records of a workspace's moves, in its editor store
/// ([`Workspace::editor_sessions`](crate::Workspace::editor_sessions)):
/// `moves/` and `moves-held/` there. One value serves a workspace for as
/// long as it is open ([`Workspace::move_store`](crate::Workspace::move_store)).
///
/// One call at a time changes the records of one move. Every call that
/// writes, replaces or removes a record first takes the move for itself,
/// and keeps it until it answers: its reads of the move's two names, its
/// write or removal and its barriers are all made while no other call of
/// this value changes or removes a record at those names. A read or a
/// barrier of another call is not kept out. A call for a move that another
/// call has is refused at once (`ChanError::WriteConflict`), with nothing
/// read or written; it never waits. That is what makes a record's
/// replacement and removal safe, since each reads the name and then
/// renames over it or unlinks it in two calls. Every other process is kept
/// from the store by the workspace's writer lock.
///
/// What `Done` means for a write, a removal or a proof of this store. On
/// Unix the change is on stable storage: a record written was synced in a
/// temporary before it was given its name, its directory and the store's
/// root were synced after, and it was read back from its name; a record
/// removed had its directory synced after the unlink; a record proved was
/// synced through the handle that read it, with its directory and the
/// store's root. Off Unix no directory is synced and a file open to read
/// cannot be flushed, so `Done` says less: the temporary was flushed, the
/// rename or the unlink returned, and the record was read back from its
/// name, or read and looked at a second time for a proof. That holds
/// across the death of the process and promises nothing across a power
/// loss.
///
/// A record is proved as one file. The file a write reads back, or a
/// barrier reads, is known by its whole file number and by its length, its
/// modification time and its change time, taken through the handle before
/// its bytes are read. A write's file must be the temporary it synced,
/// which it pins before it gives it the name; a barrier's must still be at
/// the name, with those very marks, when the barrier ends; and either ends
/// only while the path the store is registered at still holds the
/// directory this value opened. What this value remembers as proved is
/// remembered of that file, and counts only while the name holds it
/// unchanged.
///
/// A volume that answers no whole file number for a file, or no change
/// time, proves no record: on Windows, one with no 128-bit file id, or
/// whose file system keeps no change time. No write of a record and no
/// barrier is `Done` there, however often it is repeated; and where the
/// volume answers no whole number, no removal and no absence proof is
/// either, since the store's root then has no number to be found at its
/// path by. So where a call's doc says that the same call again settles
/// an `Unknown`, as those of [`hold`](Self::hold),
/// [`remove_open`](Self::remove_open), [`remove_held`](Self::remove_held),
/// [`prune_done`](Self::prune_done) and the steps of a held envelope do,
/// it says so of a volume that can prove a record.
///
/// What the marks cannot show is not seen: a write in place that keeps a
/// file's length and falls in the same tick of the file system's clock as
/// the file's last change; a write through a shared mapping to a page that
/// is already dirty, until that page is written back; a directory on the
/// way to the record renamed away and back; and, for a proof remembered
/// after the handle it was taken through closed, a new file given the
/// freed number, and the same marks, within the same tick.
pub struct MoveStore {
    records: Arc<SidecarStore>,
    state: Mutex<StoreState>,
    /// The moves, by intent id, that a value of this process owns
    /// ([`LiveOwner`]). Its own mutex guards the set alone and is held for
    /// one insertion or one removal.
    live: Arc<Mutex<HashSet<String>>>,
}

impl MoveStore {
    pub(crate) fn records(&self) -> &SidecarStore {
        &self.records
    }

    /// The move records kept in `records`. Nothing is read or written, and
    /// no directory is made.
    pub(crate) fn open(records: Arc<SidecarStore>) -> Self {
        Self {
            records,
            state: Mutex::default(),
            live: Arc::default(),
        }
    }

    /// Every record of a move that is not done, read in this call, and what
    /// this call proved of each ([`OpenIntents`]).
    ///
    /// A held envelope is answered as held, and so as something to decide
    /// from, only when a fresh barrier in this call proved it: every record
    /// the call read is read again through one handle that follows no link
    /// and must hold the same bytes, that file is synced (on Unix), its
    /// directory and every directory above it up to the store's root are
    /// synced (on Unix), and the record's name is looked at again and must
    /// name the file synced, unchanged since before it was read, in a store
    /// whose directory is still at its path ([`MoveStore`]). A held
    /// envelope or a done record whose barrier did not succeed is answered
    /// as uncertain, never left out. The call writes no record, makes no
    /// directory and removes nothing. Every failure to read is named in
    /// the answer, so the call answers `Ok` for whatever the store holds.
    pub fn open_intents(&self) -> Result<OpenIntents> {
        let scan = self.scan();
        let mut proved = self.prove_scan(&scan).into_iter().skip(scan.opens.len());
        let mut found = OpenIntents {
            intents: scan.opens,
            unproved: scan.unreadable,
            ..OpenIntents::default()
        };
        for done in scan.dones {
            if !matches!(proved.next(), Some(Outcome::Done(()))) {
                found.uncertain.push(done);
            }
        }
        for held in scan.held {
            if matches!(proved.next(), Some(Outcome::Done(()))) {
                found.held.push(held);
            } else {
                found.uncertain.push(held.open);
            }
        }
        Ok(found)
    }

    /// What each done move did, for every done record this call proved
    /// durable under its name, sorted by intent id. A done record the call
    /// could not prove is left out here and is answered by
    /// [`open_intents`](Self::open_intents) as uncertain.
    ///
    /// The call reads and proves as [`open_intents`](Self::open_intents)
    /// does, with the same syncs, and writes nothing. It answers `Ok` for
    /// whatever the store holds.
    pub fn done_mappings(&self) -> Result<Vec<DoneMapping>> {
        let scan = self.scan();
        let proved = self.prove_scan(&scan);
        let answers = proved.iter().skip(scan.opens.len());
        Ok(scan
            .dones
            .iter()
            .zip(answers)
            .filter(|(_, answer)| matches!(answer, Outcome::Done(())))
            .filter_map(|(done, _)| DoneMapping::of(done))
            .collect())
    }

    /// Read every record of the store ([`scan_in`]).
    pub(crate) fn scan(&self) -> Scan {
        scan_in(&self.records)
    }

    /// Run the fresh barrier over every record `scan` read
    /// ([`SidecarStore::reprove_in`]), each with the bytes the scan read,
    /// and answer once per record: for the open records, then the done
    /// ones, then the held envelopes, each in the scan's sequence. The
    /// records of one directory share its syncs. Nothing remembered spares
    /// a record its barrier here. What the barrier proved is remembered in
    /// the place of what was remembered of the record when the barriers
    /// began; where a write of the record ended meanwhile, what that write
    /// left remembered is newer than the proof, and stays. The call holds
    /// no move, so it keeps no write out.
    pub(crate) fn prove_scan(&self, scan: &Scan) -> Vec<Outcome<()>> {
        let moves = scan.opens.iter().chain(&scan.dones);
        let moves: Vec<(String, &[u8])> = moves
            .map(|intent| (record_name(intent.intent_id()), intent.bytes.as_slice()))
            .collect();
        let held = scan.held.iter();
        let held: Vec<(String, &[u8])> = held
            .map(|held| (record_name(held.intent_id()), held.bytes.as_slice()))
            .collect();
        let prove = |dir: &str, records: &[(String, &[u8])]| {
            let records: Vec<(&str, &[u8])> = records
                .iter()
                .map(|(name, bytes)| (name.as_str(), *bytes))
                .collect();
            self.records.reprove_in(dir, &records)
        };
        let named = |dir: &str, records: &[(String, &[u8])]| -> Vec<String> {
            let rel = |(name, _): &(String, &[u8])| format!("{dir}/{name}");
            records.iter().map(rel).collect()
        };
        let mut rels = named(MOVES, &moves);
        rels.extend(named(MOVES_HELD, &held));
        let before = self.remembered(&rels);
        let mut answers = prove(MOVES, &moves);
        answers.extend(prove(MOVES_HELD, &held));
        let bytes = moves.iter().chain(&held).map(|(_, bytes)| *bytes);
        let proved = rels.iter().zip(bytes).zip(before).zip(answers);
        proved
            .map(|(((rel, bytes), was), answer)| self.remembering_since(rel, bytes, was, answer))
            .collect()
    }

    /// Take what `scan` read into what this value knows of the store's
    /// sequence and of the private names its moves hold. Nothing known is
    /// given up for it: the largest place known becomes the larger of
    /// itself and the largest place of an open record, a done record or
    /// the open record of a held envelope in `scan`, and the names known
    /// gain those every open record of `scan` seals, a held envelope's
    /// included. So a scan made before a move was sealed, and merged after,
    /// neither lowers the sequence nor frees a name. One hold of the
    /// store's mutex, with no file touched.
    pub(crate) fn merge(&self, scan: &Scan) {
        let held = scan.held.iter().map(|held| &held.open);
        let records = scan.opens.iter().chain(&scan.dones).chain(held);
        let (mut largest, mut names) = (None, Vec::new());
        for record in records {
            largest = largest.max(Some(record.wire.order));
            names.extend(private_leaves(&record.wire).map(str::to_string));
        }
        let mut state = self.state();
        state.issued = state.issued.max(largest);
        state.pending.extend(names);
    }

    /// Merge one scan of the store into what this value knows
    /// ([`merge`](Self::merge)), unless one was merged before. A scan that
    /// could not read every record is merged and is the error: what the
    /// unread record holds is not known, and the next call scans again.
    /// The scan is made with the store's mutex released.
    fn know_the_store(&self) -> Result<()> {
        if self.state().merged {
            return Ok(());
        }
        let scan = self.scan();
        self.merge(&scan);
        if let Some(unread) = scan.unreadable.first() {
            return Err(ChanError::Io(format!(
                "the move record {unread} cannot be read, so the store's moves are not all known"
            )));
        }
        self.state().merged = true;
        Ok(())
    }

    /// Whether a move of this store holds the private name `leaf`, one
    /// path component: a name an open record or a held envelope of the
    /// store seals, or one a move this value sealed took. The first call
    /// reads the store's records to know ([`scan`](Self::scan)), and a
    /// store with a record that cannot be read is an error, never "not
    /// taken". Nothing is written.
    pub(crate) fn name_taken(&self, leaf: &str) -> Result<bool> {
        self.know_the_store()?;
        Ok(self.state().pending.contains(leaf))
    }

    /// Take the move `intent_id` for one value of this process, until the
    /// guard answered is dropped: `None` where a value already owns it, at
    /// once and with no wait. It is memory alone and says nothing of the
    /// move's records, which a call changes under its own hold
    /// ([`MoveStore`]).
    pub(crate) fn own(&self, intent_id: &str) -> Option<LiveOwner> {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.insert(intent_id.to_string()).then(|| LiveOwner {
            live: Arc::clone(&self.live),
            id: intent_id.to_string(),
        })
    }

    /// Read again the records of the move `owner` owns, its two names
    /// `moves/<intent id>.json` and `moves-held/<intent id>.json`, by the
    /// very rules [`scan`](Self::scan) reads every file of the store by: a
    /// name that holds nothing is no record, and one that holds anything
    /// but that intent's record is named unreadable. While `owner` lives no
    /// other value of this process writes either name, so what this reads
    /// is what the move's records are until it is dropped. It makes
    /// nothing, removes nothing, syncs nothing and proves nothing.
    pub(crate) fn scan_owned(&self, owner: &LiveOwner) -> Scan {
        let mut scan = Scan::default();
        let name = record_name(&owner.id);
        for dir in [MOVES, MOVES_HELD] {
            read_record(&self.records, dir, &name, &mut scan);
        }
        scan
    }

    /// Which of a move's records its name, `moves/<intent id>.json`, holds
    /// now: `open`, `unproved` where one is given, nothing, or anything
    /// else. One strict read of the name; nothing is written or proved,
    /// and no hold on the move is taken.
    pub(crate) fn standing<'a>(
        &self,
        open: &'a MoveIntent,
        unproved: Option<&'a MoveIntent>,
    ) -> Result<Standing<'a>> {
        let rel = format!("{MOVES}/{}", record_name(open.intent_id()));
        Ok(
            match self.records.read_strict(&rel, RECOVERY_RECORD_LIMIT)? {
                StrictRead::Absent => Standing::Absent,
                StrictRead::Bytes(found) => {
                    let mut own = [Some(open), unproved].into_iter().flatten();
                    let held = own.find(|record| record.bytes == found);
                    held.map_or(Standing::Other, Standing::Holds)
                }
                _ => Standing::Other,
            },
        )
    }

    /// Create the open record of a move, `open`, at
    /// `moves/<intent id>.json`, with the place this store gives it in the
    /// sequence of its moves: `open` is given that place, and holds the
    /// bytes written, before anything is written.
    ///
    /// The place is one above the largest any record of the store holds,
    /// and above every place this value gave before, and zero in a store
    /// that never held a move; the first call reads the store's records to
    /// know ([`scan`](Self::scan)). The place and
    /// the private names `open` seals are taken in one hold of the store's
    /// mutex, before the write, and stay taken whatever the write answers.
    /// A store with a record that cannot be read, and one with a record at
    /// the last place there is, refuse. So does a move whose
    /// `moves-held/<intent id>.json` holds anything.
    ///
    /// The record is created as [`hold`](Self::hold) creates an envelope:
    /// the name is read strictly and must hold nothing; `moves/` is made
    /// where it is absent, and the store's root then synced (on Unix); the
    /// bytes are synced in a temporary, which takes the name only while
    /// nothing has it; the directory and the store's root are synced (on
    /// Unix); and the name is read back.
    ///
    /// `Done`: the record is at its name, durably on Unix ([`MoveStore`]
    /// says what `Done` means elsewhere). `NotDone`: nothing was written.
    /// `Unknown`: the record may be at its name with nothing saying it
    /// would survive a crash. A call made while another call has the move
    /// is `NotDone` with nothing read ([`MoveStore`]).
    pub(crate) fn seal_open(&self, open: &mut MoveIntent) -> Outcome<()> {
        let claim = match self.claim(open.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        if let Err(error) = self.know_the_store() {
            return Outcome::NotDone(error);
        }
        let name = record_name(open.intent_id());
        let refused = |why: &str| {
            Outcome::NotDone(ChanError::Io(format!(
                "the open record {MOVES}/{name} is not written: {why}"
            )))
        };
        let names: Vec<String> = private_leaves(&open.wire).map(str::to_string).collect();
        let Some(order) = self.reserve(names) else {
            return refused("a record of the store holds the last place of its sequence");
        };
        let mut wire = open.wire.clone();
        wire.order = order;
        match record_of(wire) {
            Ok(sealed) => *open = sealed,
            Err(why) => return refused(why),
        }
        let held = format!("{MOVES_HELD}/{name}");
        match self.records.read_strict(&held, RECOVERY_RECORD_LIMIT) {
            Ok(StrictRead::Absent) => {}
            Ok(_) => return Outcome::NotDone(ChanError::PathAlreadyExists(held)),
            Err(error) => return Outcome::NotDone(error),
        }
        let rel = format!("{MOVES}/{name}");
        match self.settle(&claim, &rel, None, &open.bytes) {
            Outcome::Done(()) => {}
            other => return other,
        }
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::Sealed)
        );
        settled(reached, &rel, ())
    }

    /// Take the next place in the sequence of the store's moves, and the
    /// private names `names` with it, in one hold of the store's mutex.
    /// `None` where the largest place known is the last there is: nothing
    /// is taken.
    fn reserve(&self, names: Vec<String>) -> Option<u64> {
        let mut state = self.state();
        let order = match state.issued {
            None => 0,
            Some(issued) => issued.checked_add(1)?,
        };
        state.issued = Some(order);
        state.pending.extend(names);
        Some(order)
    }

    /// Replace the open record `prior` of a move, at
    /// `moves/<intent id>.json`, with `next`, another record of the same
    /// move, only while the name holds exactly the bytes of `prior`,
    /// and answer this call's hold on the move with the record's name.
    ///
    /// The record is replaced as [`advance_held`](Self::advance_held)
    /// replaces an envelope: the name is read strictly first; the new
    /// bytes are synced in a temporary; the name is read once more,
    /// through one handle, and must still hold `prior`; the temporary is
    /// renamed over the name, with nothing unlinked; `moves/` and the
    /// store's root are synced (on Unix); and the name is read back. Where
    /// the name already holds exactly the bytes of `next`, as after a call
    /// that answered `Unknown`, those bytes are proved durable afresh in
    /// this call, and nothing is written.
    ///
    /// `Done`: `next` is at the name, durably ([`MoveStore`]), and the
    /// hold answered keeps every other call from the move's records until
    /// it is dropped. `NotDone`: nothing was replaced. `Unknown`: the name
    /// may hold either record, with nothing saying `next` would survive a
    /// crash; the same call again, with the same two records, settles it.
    /// A call made while another call has the move is `NotDone` with
    /// nothing read ([`MoveStore`]).
    fn replace_open<'s>(
        &'s self,
        prior: &MoveIntent,
        next: &MoveIntent,
    ) -> Outcome<(Claim<'s>, String)> {
        let claim = match self.claim(prior.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let rel = format!("{MOVES}/{}", record_name(prior.intent_id()));
        match self.settle(&claim, &rel, Some(&prior.bytes), &next.bytes) {
            Outcome::Done(()) => Outcome::Done((claim, rel)),
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(error) => Outcome::Unknown(error),
        }
    }

    /// Replace the open record `prior` of a move with `next`, the same
    /// move's record with the witness of its placeholder
    /// ([`MoveIntent::witnessed`]), only while its name holds exactly the
    /// bytes of `prior`: the replacement, its syncs and its answers are
    /// [`replace_open`](Self::replace_open)'s, made under one hold on the
    /// move that lasts until this call answers.
    #[cfg(unix)]
    pub(crate) fn amend(&self, prior: &MoveIntent, next: &MoveIntent) -> Outcome<()> {
        let (_claim, rel) = match self.replace_open(prior, next) {
            Outcome::Done(held) => held,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::Witnessed)
        );
        settled(reached, &rel, ())
    }

    /// A restore may publish beside the source only after this replacement
    /// and the sync of its directory have both succeeded.
    pub(crate) fn record_beside(&self, prior: &MoveIntent, next: &MoveIntent) -> Outcome<()> {
        let (_claim, rel) = match self.replace_open(prior, next) {
            Outcome::Done(held) => held,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::BesideRecorded)
        );
        settled(reached, &rel, ())
    }

    /// Replace the open record `prior` of a move with `next`, the same
    /// move's record with its spare taken as its private name
    /// ([`MoveIntent::switched`]), only while its name holds exactly the
    /// bytes of `prior`: the replacement, its syncs and its answers are
    /// [`replace_open`](Self::replace_open)'s, made under one hold on the
    /// move that lasts until this call answers. Nothing in the user's tree
    /// is touched.
    pub(crate) fn switch(&self, prior: &MoveIntent, next: &MoveIntent) -> Outcome<()> {
        let (_claim, rel) = match self.replace_open(prior, next) {
            Outcome::Done(held) => held,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::SpareSwitched)
        );
        settled(reached, &rel, ())
    }

    /// Replace the open record `prior` of a move with `next`, the same
    /// move's record with its installed switch
    /// ([`MoveIntent::installed`]), only while its name holds exactly the
    /// bytes of `prior`: the replacement, its syncs and its answers are
    /// [`replace_open`](Self::replace_open)'s, made under one hold on the
    /// move that lasts until this call answers.
    pub(crate) fn installed(&self, prior: &MoveIntent, next: &MoveIntent) -> Outcome<()> {
        let (_claim, rel) = match self.replace_open(prior, next) {
            Outcome::Done(held) => held,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::Installed)
        );
        settled(reached, &rel, ())
    }

    /// Replace the installed record `prior` of a move with `next`, the same
    /// move's done record ([`MoveIntent::done`]), only while its name holds
    /// exactly the bytes of `prior`: the replacement, its syncs and its
    /// answers are [`replace_open`](Self::replace_open)'s, made under one
    /// hold on the move that lasts until this call answers.
    pub(crate) fn completed(&self, prior: &MoveIntent, next: &MoveIntent) -> Outcome<()> {
        let (_claim, rel) = match self.replace_open(prior, next) {
            Outcome::Done(held) => held,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::Completed)
        );
        settled(reached, &rel, ())
    }

    /// Prove that the open record `open` of a move stands: its name,
    /// `moves/<intent id>.json`, read strictly, holds exactly the bytes of
    /// `open`, and those bytes are on stable storage there
    /// ([`prove`](Self::prove): by what this value remembers of the very
    /// file the name still holds, and otherwise by a fresh barrier, with
    /// its syncs). The read and the proof are made under one hold on the
    /// move. Nothing is written.
    ///
    /// `Done`: the record is at its name, durably ([`MoveStore`]).
    /// `NotDone`: the name holds nothing, or anything but these bytes, or
    /// could not be read, or another call has the move; nothing was
    /// synced. `Unknown`: the name holds the record and its barrier did
    /// not succeed.
    pub(crate) fn prove_open(&self, open: &MoveIntent) -> Outcome<()> {
        let claim = match self.claim(open.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let rel = format!("{MOVES}/{}", record_name(open.intent_id()));
        let proved = match self.records.read_strict(&rel, RECOVERY_RECORD_LIMIT) {
            Ok(StrictRead::Bytes(found)) if found == open.bytes => self.prove(&rel, &open.bytes),
            Ok(_) => Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None,
            }),
            Err(error) => Outcome::NotDone(error),
        };
        drop(claim);
        proved
    }

    /// Write the held envelope of the move `open` records, holding `paths`
    /// and `debts`, at `moves-held/<intent id>.json`, and answer it as
    /// written. An envelope with no path records private names alone. An
    /// envelope a reader would refuse is not written: one that lists a path
    /// or a private name twice, or a draft for a pending path, among the
    /// rest.
    ///
    /// An envelope is written only beside the open record it holds: before
    /// the envelope's own name is looked at, `moves/<intent id>.json` is
    /// read strictly and must hold exactly the bytes of `open`. A done
    /// record there, an open one of other bytes, bytes that are no record
    /// and an absent name all refuse, with nothing written.
    ///
    /// Then the envelope's name is read strictly. Where it holds nothing,
    /// the envelope is created by a call that never replaces an entry:
    /// `moves-held/` is made where it is absent, and the store's root then
    /// synced (on Unix); the bytes are synced in a temporary, which takes
    /// the name only while nothing has it; the directory and the store's
    /// root are synced (on Unix); and the name is read back. Where it holds
    /// exactly this envelope's bytes, as after a call that answered
    /// `Unknown` or a process that was killed, those bytes are proved
    /// durable afresh in this call (read again through one handle, the
    /// file, its directory and the store's root synced, on Unix, and the
    /// name looked at again), unless this value itself brought them to
    /// `Done` or proved them before in the very file the name still holds,
    /// unchanged since. Where it holds anything else, the name keeps it.
    ///
    /// `Done` carries the envelope, whose bytes are at its name, durably on
    /// Unix ([`MoveStore`] says what `Done` means elsewhere). `NotDone`:
    /// nothing was written. `Unknown`: the envelope may be at its name with
    /// nothing saying it would survive a crash, so nothing may be decided
    /// from it; the same call again settles it, except on a volume that
    /// proves nothing ([`MoveStore`]). A call made while another call has
    /// the move is `NotDone` with nothing read ([`MoveStore`]).
    pub fn hold(
        &self,
        open: &MoveIntent,
        paths: &[HeldPath],
        debts: &[PrivateDebt],
    ) -> Outcome<HeldMove> {
        let claim = match self.claim(open.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let name = record_name(open.intent_id());
        match self
            .records
            .read_strict(&format!("{MOVES}/{name}"), RECOVERY_RECORD_LIMIT)
        {
            Ok(StrictRead::Bytes(beside)) if beside == open.bytes => {}
            Ok(_) => {
                return Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None,
                })
            }
            Err(error) => return Outcome::NotDone(error),
        }
        let held = match envelope_of(open, paths, debts) {
            Ok(held) => held,
            Err(why) => {
                return Outcome::NotDone(ChanError::Io(format!(
                    "the held envelope of move {} is not written: {why}",
                    open.intent_id()
                )))
            }
        };
        let rel = format!("{MOVES_HELD}/{name}");
        match self.settle(&claim, &rel, None, &held.bytes) {
            Outcome::Done(()) => {}
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        }
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(if paths.is_empty() {
                crate::move_hooks::Transition::DebtRecorded
            } else {
                crate::move_hooks::Transition::Held
            })
        );
        settled(reached, &rel, held)
    }

    /// Remove the open record of a move, `moves/<intent id>.json`, only
    /// while that name holds exactly the bytes of `open`, and make its
    /// absence durable. A done record is not removed here, whatever its
    /// name holds: `open` that is done is refused before anything is read
    /// ([`prune_done`](Self::prune_done) removes a done record).
    ///
    /// A held envelope of the same move must first be known durable, and
    /// must hold this very record: where `moves-held/<intent id>.json`
    /// holds anything, this value must have brought those exact bytes to
    /// `Done` or proved them ([`hold`](Self::hold),
    /// [`open_intents`](Self::open_intents)) in the very file the name
    /// still holds, unchanged since, and they must be an envelope whose
    /// open record is, byte for byte, `open`. The call proves nothing
    /// of the envelope itself and otherwise refuses, the open record left:
    /// an envelope written beside another revision of the record decides
    /// nothing for this one. Then the record's name is read strictly: a
    /// done record, an open one of other bytes or anything else there is
    /// refused (`ChanError::WriteConflict`) and left. A name that holds
    /// `open`'s bytes is unlinked, and `moves/` is synced (on Unix), also
    /// where the name was already absent. `moves-held/` is not synced.
    /// Nothing is unlinked at a name read as absent: a file that takes it
    /// after that read is left, and refuses the call.
    ///
    /// `Done`: the name holds nothing, durably on Unix ([`MoveStore`] says
    /// what `Done` means elsewhere). `NotDone`: nothing was removed.
    /// `Unknown`: the unlink was issued and it, or the sync, failed; the
    /// same call again settles it, except on a volume that proves nothing
    /// ([`MoveStore`]). A call made while another call has the move is
    /// `NotDone` with nothing read ([`MoveStore`]).
    pub fn remove_open(&self, open: &MoveIntent) -> Outcome<()> {
        if open.is_done() {
            return Outcome::NotDone(ChanError::Io(format!(
                "the record of move {} is done, and is not removed as an open record",
                open.intent_id()
            )));
        }
        let claim = match self.claim(open.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let name = record_name(open.intent_id());
        let held = format!("{MOVES_HELD}/{name}");
        match self.records.read_strict(&held, RECOVERY_RECORD_LIMIT) {
            Ok(StrictRead::Absent) => {}
            Ok(StrictRead::Bytes(envelope)) if self.remembers(&held, &envelope) => {
                let embedded = matches!(
                    decode_held(&envelope),
                    Decoded::Record(found) if found.open.bytes == open.bytes
                );
                if !embedded {
                    return Outcome::NotDone(ChanError::Io(format!(
                        "the move record {held} is not a held envelope of this very open \
                         record, so the open record beside it stays"
                    )));
                }
            }
            Ok(_) => {
                return Outcome::NotDone(ChanError::Io(format!(
                    "the move record {held} is not proved durable, so the open record beside it \
                     stays"
                )))
            }
            Err(error) => return Outcome::NotDone(error),
        }
        let rel = format!("{MOVES}/{name}");
        match self.drop_record(&claim, &rel, &open.bytes) {
            Outcome::Done(()) => settled(
                move_point!(
                    self.records.root(),
                    &rel,
                    Durable(crate::move_hooks::Transition::OpenRemoved)
                ),
                &rel,
                (),
            ),
            other => other,
        }
    }

    /// Remove the held envelope `held`, `moves-held/<intent id>.json`, once
    /// it holds nothing back: every path of it released, no private name
    /// owed, and no open record of its move left.
    ///
    /// An envelope with a path that is not released, or with a private name
    /// still owed, is refused. Then `moves/<intent id>.json` is read
    /// strictly and must hold nothing, and that absence is made durable in
    /// this call with nothing unlinked: `moves/` is synced (on Unix), or
    /// the store's root where `moves/` is absent, and the name is looked at
    /// again. A file found at the name, by the read or by that second look,
    /// refuses the call and is left. Then the envelope's name is read
    /// strictly: anything there but exactly `held`'s bytes is refused
    /// (`ChanError::WriteConflict`) and left. Those bytes are unlinked, and
    /// `moves-held/` is synced (on Unix), also where the name was already
    /// absent. Nothing is unlinked at a name read as absent: a file that
    /// takes it after that read is left, and refuses the call.
    ///
    /// `Done`: neither name holds anything, durably on Unix ([`MoveStore`]
    /// says what `Done` means elsewhere). `NotDone`: nothing was removed.
    /// `Unknown`: a sync, the second look, or the unlink once issued,
    /// failed, or the directories above the open record's name changed
    /// while its absence was synced; the same call again settles it,
    /// except on a volume that proves nothing ([`MoveStore`]). A call made
    /// while another call has the move is `NotDone` with nothing read
    /// ([`MoveStore`]).
    pub fn remove_held(&self, held: &HeldMove) -> Outcome<()> {
        let released = |path: &HeldPath| path.phase == HeldPhase::Released;
        if !held.paths.iter().all(released) || !held.debts.is_empty() {
            return Outcome::NotDone(ChanError::Io(format!(
                "the held envelope of move {} still holds a path or a private name",
                held.intent_id()
            )));
        }
        let claim = match self.claim(held.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let name = record_name(held.intent_id());
        let open = format!("{MOVES}/{name}");
        match self.records.read_strict(&open, RECOVERY_RECORD_LIMIT) {
            Ok(StrictRead::Absent) => {}
            Ok(_) => {
                return Outcome::NotDone(ChanError::Io(format!(
                    "the move record {open} is still there, so the held envelope beside it stays"
                )))
            }
            Err(error) => return Outcome::NotDone(error),
        }
        match self.records.prove_absent(&open) {
            Outcome::Done(()) => {}
            other => return other,
        }
        let rel = format!("{MOVES_HELD}/{name}");
        match self.drop_record(&claim, &rel, &held.bytes) {
            Outcome::Done(()) => settled(
                move_point!(
                    self.records.root(),
                    &rel,
                    Durable(crate::move_hooks::Transition::HeldRemoved)
                ),
                &rel,
                (),
            ),
            other => other,
        }
    }

    /// Remove every done record whose move completed seven days or more
    /// before `now`, and answer how many this call removed. A record that
    /// completed less than seven days before `now`, or after it, as when
    /// the clock went back, is kept, and so is every file that is no done
    /// record.
    ///
    /// A record is removed only while its name holds exactly the bytes this
    /// call read: the name is read again and unlinked, and `moves/` is
    /// synced (on Unix) after each one. Every record that is due is tried,
    /// whatever another one answered. A record whose move another call has
    /// is refused as one of other bytes is, with nothing read
    /// ([`MoveStore`]).
    ///
    /// A call that finds no record due removes nothing and still syncs
    /// `moves/` (on Unix), where that directory is there, before it
    /// answers: a record that an earlier call unlinked before its own sync
    /// failed, or that a process unlinked and died before syncing, is
    /// durably gone only then.
    ///
    /// `Done`: every record that was due is gone, durably on Unix, and so
    /// is every record a prune unlinked before this call
    /// ([`MoveStore`] says what `Done` means elsewhere). `NotDone`:
    /// nothing was removed, and the error is the first refusal. `Unknown`:
    /// a removal failed once its unlink was issued, or one was refused
    /// after another succeeded, or nothing was due and the sync of
    /// `moves/` failed; the same call again settles it.
    pub fn prune_done(&self, now: SystemTime) -> Outcome<usize> {
        // A clock before the epoch is before every completion.
        let now = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let (mut pruned, mut refused, mut unsure) = (0usize, None, None);
        for done in self.scan().dones {
            if !done
                .wire
                .completed_at
                .is_some_and(|completed_at| past_keeping(completed_at, now))
            {
                continue;
            }
            let rel = format!("{MOVES}/{}", record_name(done.intent_id()));
            let claim = match self.claim(done.intent_id()) {
                Ok(claim) => claim,
                Err(busy) => {
                    refused.get_or_insert(busy);
                    continue;
                }
            };
            let removed = match self.drop_record(&claim, &rel, &done.bytes) {
                Outcome::Done(()) => settled(
                    move_point!(
                        self.records.root(),
                        &rel,
                        Durable(crate::move_hooks::Transition::DonePruned)
                    ),
                    &rel,
                    (),
                ),
                other => other,
            };
            match removed {
                Outcome::Done(()) => pruned += 1,
                Outcome::NotDone(error) => {
                    refused.get_or_insert(error);
                }
                Outcome::Unknown(error) => {
                    unsure.get_or_insert(error);
                }
            }
        }
        match (unsure, refused) {
            (Some(error), _) => Outcome::Unknown(error),
            (None, Some(error)) if pruned == 0 => Outcome::NotDone(error),
            (None, Some(error)) => Outcome::Unknown(error),
            // No removal of this call synced the directory, and one before
            // it may have unlinked there without a sync that succeeded.
            (None, None) if pruned == 0 => match self.records.sync_removals(MOVES) {
                Outcome::Done(()) => Outcome::Done(pruned),
                Outcome::NotDone(error) | Outcome::Unknown(error) => Outcome::Unknown(error),
            },
            (None, None) => Outcome::Done(pruned),
        }
    }

    /// Remove the done record `done` where its move completed seven days
    /// or more before `now`, as [`prune_done`](Self::prune_done) removes
    /// each record it finds due, for a caller that owns that one move
    /// ([`own`](Self::own)) and read its record under that ownership: the
    /// record is unlinked only while its name holds exactly `done`'s bytes,
    /// and `moves/` is synced after (on Unix), also where the name was
    /// already absent.
    ///
    /// `Done(true)`: the record was due and its name holds nothing, durably
    /// on Unix ([`MoveStore`] says what `Done` means elsewhere).
    /// `Done(false)`: the record is not due, its completion being less than
    /// seven days before `now` or after it; nothing was read or written.
    /// `NotDone`: nothing was removed. `Unknown`: the unlink was issued and
    /// it, or the sync, failed. A call made while another call has the
    /// move is `NotDone` with nothing read ([`MoveStore`]).
    pub(crate) fn prune_owned(&self, done: &MoveIntent, now: SystemTime) -> Outcome<bool> {
        // A clock before the epoch is before every completion.
        let now = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let due = done.wire.completed_at;
        if !due.is_some_and(|completed_at| past_keeping(completed_at, now)) {
            return Outcome::Done(false);
        }
        let claim = match self.claim(done.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let rel = format!("{MOVES}/{}", record_name(done.intent_id()));
        match self.drop_record(&claim, &rel, &done.bytes) {
            Outcome::Done(()) => settled(
                move_point!(
                    self.records.root(),
                    &rel,
                    Durable(crate::move_hooks::Transition::DonePruned)
                ),
                &rel,
                true,
            ),
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(error) => Outcome::Unknown(error),
        }
    }

    /// Record that the path `path` of the held envelope `held` is retiring,
    /// with `draft` as the draft its unsaved text was kept as, `None` for a
    /// path with no such text, and answer the envelope as written. The
    /// path must be pending in `held`; one that is not held, or is past
    /// pending, is refused with nothing read or written.
    ///
    /// The envelope's file, `moves-held/<intent id>.json`, is replaced, and
    /// only while it holds exactly the bytes of `held`, the envelope its
    /// owner last wrote or read: the name is read strictly first, and a
    /// name that holds anything else, another owner's write of the same
    /// envelope included, or nothing, is refused
    /// (`ChanError::WriteConflict`) and left. The new bytes are synced in a
    /// temporary; the name is read once more, through one handle, and must
    /// still hold the bytes of `held`, else it is refused the same way, or
    /// with `ChanError::SpecialFile` where an entry that is no regular file
    /// has taken the name; the temporary is renamed over the name, with
    /// nothing unlinked; `moves-held/` and the store's root are synced (on
    /// Unix); and the name is read back. Where the name already
    /// holds exactly the new envelope's bytes, as after a call that
    /// answered `Unknown` or a process that was killed, those bytes are
    /// proved durable afresh in this call (read again through one handle,
    /// the file, its directory and the store's root synced, on Unix, and
    /// the name looked at again), and nothing is written.
    ///
    /// `Done` carries the new envelope, whose bytes are at its name,
    /// durably on Unix ([`MoveStore`] says what `Done` means elsewhere).
    /// `NotDone`: nothing was replaced. `Unknown`: the name may hold either
    /// envelope, with nothing saying the new one would survive a crash, so
    /// nothing may be decided from it; the same call again, with the same
    /// `held`, settles it, except on a volume that proves nothing
    /// ([`MoveStore`]). A call made while another call has the move is
    /// `NotDone` with nothing read ([`MoveStore`]).
    pub fn advance_held(
        &self,
        held: &HeldMove,
        path: &str,
        draft: Option<HeldDraft>,
    ) -> Outcome<HeldMove> {
        let mut paths = held.paths.clone();
        let pending = |at: &&mut HeldPath| at.path == path && at.phase == HeldPhase::Pending;
        let Some(retiring) = paths.iter_mut().find(pending) else {
            return Outcome::NotDone(ChanError::Io(format!(
                "the held envelope of move {} holds no pending path {path}",
                held.intent_id()
            )));
        };
        retiring.phase = HeldPhase::Retiring;
        retiring.draft = draft;
        let claim = match self.claim(held.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let (rel, next) = match self.replace_held(&claim, held, &paths, &held.debts) {
            Outcome::Done(replaced) => replaced,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::HeldAdvanced)
        );
        settled(reached, &rel, next)
    }

    /// Remove only the editor files a retiring decision authorizes. The
    /// caller owns both keys until a subsequent [`Self::release_path`].
    /// Repeating the call after a partial removal also syncs every absence.
    pub fn retire_parts(&self, held: &HeldMove, path: &str) -> Result<()> {
        let _claim = self.claim(held.intent_id())?;
        self.prove(&held.record_path(), &held.bytes).into_result()?;
        held.remove_parts(self.records(), path)
    }

    /// Record that the path `path` of the held envelope `held` is released,
    /// and answer the envelope as written. The path must be retiring in
    /// `held`; one that is not held, is still pending or is released
    /// already is refused with nothing read or written. The draft the path
    /// records stays recorded.
    ///
    /// The envelope's file is replaced as
    /// [`advance_held`](Self::advance_held) replaces it, with the same
    /// reads, the same syncs of the temporary and, on Unix, of
    /// `moves-held/` and the store's root, and the same fresh proof of a
    /// new envelope found already at the name; its answers mean the same.
    /// A name that does not hold exactly the bytes of `held` is refused
    /// and left (`ChanError::WriteConflict`, or `ChanError::SpecialFile`
    /// for an entry that is no regular file found at the second read).
    pub fn release_path(&self, held: &HeldMove, path: &str) -> Outcome<HeldMove> {
        let mut paths = held.paths.clone();
        let retiring = |at: &&mut HeldPath| at.path == path && at.phase == HeldPhase::Retiring;
        let Some(released) = paths.iter_mut().find(retiring) else {
            return Outcome::NotDone(ChanError::Io(format!(
                "the held envelope of move {} holds no retiring path {path}",
                held.intent_id()
            )));
        };
        released.phase = HeldPhase::Released;
        let claim = match self.claim(held.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let (rel, next) = match self.replace_held(&claim, held, &paths, &held.debts) {
            Outcome::Done(replaced) => replaced,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::PathReleased)
        );
        settled(reached, &rel, next)
    }

    /// Record that the held envelope `held` no longer owes the private
    /// name at `private_path`, relative to the workspace root, and answer
    /// the envelope as written. A name `held` does not owe is refused with
    /// nothing read or written.
    ///
    /// The envelope's file is replaced as
    /// [`advance_held`](Self::advance_held) replaces it, with the same
    /// reads, the same syncs of the temporary and, on Unix, of
    /// `moves-held/` and the store's root, and the same fresh proof of a
    /// new envelope found already at the name; its answers mean the same.
    /// A name that does not hold exactly the bytes of `held` is refused
    /// and left (`ChanError::WriteConflict`, or `ChanError::SpecialFile`
    /// for an entry that is no regular file found at the second read).
    pub fn clear_private_debt(&self, held: &HeldMove, private_path: &str) -> Outcome<HeldMove> {
        let mut debts = held.debts.clone();
        let Some(owed) = debts.iter().position(|debt| debt.path == private_path) else {
            return Outcome::NotDone(ChanError::Io(format!(
                "the held envelope of move {} does not owe the private name {private_path}",
                held.intent_id()
            )));
        };
        debts.remove(owed);
        let claim = match self.claim(held.intent_id()) {
            Ok(claim) => claim,
            Err(busy) => return Outcome::NotDone(busy),
        };
        let (rel, next) = match self.replace_held(&claim, held, &held.paths, &debts) {
            Outcome::Done(replaced) => replaced,
            Outcome::NotDone(error) => return Outcome::NotDone(error),
            Outcome::Unknown(error) => return Outcome::Unknown(error),
        };
        let reached = move_point!(
            self.records.root(),
            &rel,
            Durable(crate::move_hooks::Transition::DebtCleared)
        );
        settled(reached, &rel, next)
    }

    /// Bring the name of the held envelope `held` to hold the envelope of
    /// the same open record with `paths` and `debts`, in the place of
    /// `held`'s own bytes ([`settle`](Self::settle)), and answer the
    /// envelope's store-relative name with the new envelope. `claim` is the
    /// caller's hold on the move.
    fn replace_held(
        &self,
        claim: &Claim<'_>,
        held: &HeldMove,
        paths: &[HeldPath],
        debts: &[PrivateDebt],
    ) -> Outcome<(String, HeldMove)> {
        let next = match envelope_of(&held.open, paths, debts) {
            Ok(next) => next,
            Err(why) => {
                return Outcome::NotDone(ChanError::Io(format!(
                    "the held envelope of move {} is not replaced: {why}",
                    held.intent_id()
                )))
            }
        };
        let rel = format!("{MOVES_HELD}/{}", record_name(held.intent_id()));
        match self.settle(claim, &rel, Some(&held.bytes), &next.bytes) {
            Outcome::Done(()) => Outcome::Done((rel, next)),
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(error) => Outcome::Unknown(error),
        }
    }

    /// Prove that the record at `rel` holds exactly `bytes` on stable
    /// storage: by what this value remembers, where it brought those very
    /// bytes to `Done` at that name or proved them there before and the
    /// name still holds the very file that held them, unchanged
    /// ([`remembers`](Self::remembers)), and otherwise by the fresh barrier
    /// ([`SidecarStore::reprove`]), whose `Done` is then remembered with
    /// the file it proved. For a record's own owner, with the bytes
    /// it wrote or found written; a record read from the store to be
    /// decided from goes through [`prove_scan`](Self::prove_scan), which
    /// asks the barrier whatever is remembered.
    pub(crate) fn prove(&self, rel: &str, bytes: &[u8]) -> Outcome<()> {
        if self.remembers(rel, bytes) {
            return Outcome::Done(());
        }
        self.remembering(rel, bytes, self.records.reprove(rel, bytes))
    }

    /// Bring the name `rel` to hold `next`, a record its owner is creating,
    /// in a way that can be repeated. The name is read strictly first:
    /// holding nothing, the record is created there, never over an entry
    /// ([`SidecarStore::publish_exclusive`]), and remembered once that is
    /// `Done`; holding exactly `next`, it counts only once proved
    /// ([`prove`](Self::prove)), since being readable says nothing of a
    /// crash; holding anything else, it is another owner's and is left.
    ///
    /// With `prior`, `next` is not created: it takes the place of exactly
    /// `prior`, the bytes its owner last wrote at the name. A name that
    /// holds `prior` is replaced, with nothing unlinked and only while it
    /// still holds `prior` ([`SidecarStore::replace_checked`]), and `next`
    /// is remembered once that is `Done`. What was proved at the name is
    /// forgotten before the replacement is tried, whatever it then answers:
    /// the file that was proved may no longer be a record, and the memory
    /// is kept to records that exist. No proof rests on that, since what
    /// is remembered counts only where the name still holds the very file
    /// proved ([`remembers`](Self::remembers)). A name that holds nothing
    /// is then refused as one that holds other bytes is.
    ///
    /// `_claim` is the caller's hold on the move whose record `rel` names:
    /// a write is reached only by a call that has one, so that the read
    /// made here and the write that follows it meet no other call's.
    fn settle(
        &self,
        _claim: &Claim<'_>,
        rel: &str,
        prior: Option<&[u8]>,
        next: &[u8],
    ) -> Outcome<()> {
        match self.records.read_strict(rel, RECOVERY_RECORD_LIMIT) {
            Ok(StrictRead::Bytes(found)) if found == next => self.prove(rel, next),
            Ok(StrictRead::Absent) if prior.is_none() => {
                let created = self.records.publish_exclusive(rel, next);
                self.remembering(rel, next, created)
            }
            Ok(StrictRead::Bytes(found)) if prior == Some(found.as_slice()) => {
                self.forget(rel);
                let replaced = self.records.replace_checked(rel, &found, next);
                self.remembering(rel, next, replaced)
            }
            Ok(_) => Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None,
            }),
            Err(error) => Outcome::NotDone(error),
        }
    }

    /// Remove the record at `rel` while its name holds exactly `bytes` or
    /// nothing ([`SidecarStore::remove_checked`]). What was proved at the
    /// name is forgotten first, whatever the removal then answers, so
    /// nothing remembered outlives an attempt to remove its file, and the
    /// memory is kept to records that exist. A record found at the name
    /// afterwards, of the same bytes even, is another file than the one
    /// proved and is proved by a barrier of its own, whatever is
    /// remembered ([`remembers`](Self::remembers)). `_claim` is the
    /// caller's hold on the move whose record `rel` names: a removal is
    /// reached only by a call that has one.
    fn drop_record(&self, _claim: &Claim<'_>, rel: &str, bytes: &[u8]) -> Outcome<()> {
        self.forget(rel);
        self.records.remove_checked(rel, bytes)
    }

    /// Take the records of the move `intent_id` for one call, until the
    /// value answered is dropped: `Err` (`ChanError::WriteConflict`) where
    /// another call has them, at once and with no wait. The store's mutex
    /// is held for the one insertion.
    fn claim(&self, intent_id: &str) -> std::result::Result<Claim<'_>, ChanError> {
        if !self.state().writing.insert(intent_id.to_string()) {
            return Err(ChanError::WriteConflict {
                current_mtime_ns: None,
            });
        }
        Ok(Claim {
            store: self,
            intent_id: intent_id.to_string(),
        })
    }

    /// The memory, whole whatever a thread that panicked left: every change
    /// to it is one insertion or one removal.
    fn state(&self) -> MutexGuard<'_, StoreState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether exactly `bytes` are remembered as proved at `rel` in a file
    /// the name still holds: their digest is the one remembered, and the
    /// name, looked at now, holds the very file that was proved, unchanged
    /// since, in a store whose directory is still at its path
    /// ([`SidecarStore::names_proved`]). A file of the same bytes that is
    /// another file, and the file proved once it was written, renamed or
    /// linked again, are not remembered. The store's mutex is released
    /// before the name is looked at.
    fn remembers(&self, rel: &str, bytes: &[u8]) -> bool {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let Some((known, file)) = self.state().proved.get(rel).copied() else {
            return false;
        };
        known == digest && self.records.names_proved(rel, &file)
    }

    /// Remember `bytes` as proved at `rel` in the file `file`, in place of
    /// what was remembered there.
    fn remember(&self, rel: &str, bytes: &[u8], file: crate::sidecar_store::ProvedFile) {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        self.state().proved.insert(rel.to_string(), (digest, file));
    }

    /// What is remembered at each of `rels`, in their sequence, all read
    /// under one hold of the mutex.
    fn remembered(&self, rels: &[String]) -> Vec<Option<Remembered>> {
        let state = self.state();
        rels.iter()
            .map(|rel| state.proved.get(rel).copied())
            .collect()
    }

    /// The answer of a barrier that holds no move for `bytes` at `rel`,
    /// with the file it proved remembered where it is `Done` and what is
    /// remembered at `rel` is still `was`, as it was before the barrier
    /// began. Anything else there was left by a write that ended since,
    /// which is newer than this proof, and stays. The comparison and the
    /// insertion are one hold of the mutex.
    fn remembering_since(
        &self,
        rel: &str,
        bytes: &[u8],
        was: Option<Remembered>,
        proved: Outcome<crate::sidecar_store::ProvedFile>,
    ) -> Outcome<()> {
        match proved {
            Outcome::Done(file) => {
                let digest: [u8; 32] = Sha256::digest(bytes).into();
                let mut state = self.state();
                if state.proved.get(rel).copied() == was {
                    state.proved.insert(rel.to_string(), (digest, file));
                }
                Outcome::Done(())
            }
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(error) => Outcome::Unknown(error),
        }
    }

    /// The answer of a write that left `bytes` at `rel`, or of a barrier
    /// that proved them there, with the file it answers remembered where
    /// it is `Done`.
    fn remembering(
        &self,
        rel: &str,
        bytes: &[u8],
        proved: Outcome<crate::sidecar_store::ProvedFile>,
    ) -> Outcome<()> {
        match proved {
            Outcome::Done(file) => {
                self.remember(rel, bytes, file);
                Outcome::Done(())
            }
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(error) => Outcome::Unknown(error),
        }
    }

    /// Remember nothing of `rel`.
    fn forget(&self, rel: &str) {
        self.state().proved.remove(rel);
    }
}

#[cfg(test)]
#[path = "move_intent_tests.rs"]
pub(crate) mod tests;

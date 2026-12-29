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
//! Nothing here writes a record or makes a directory, so a directory that is
//! absent holds no record. The reads answer a record as a decision only once
//! a fresh barrier in the same call proved its bytes durable under its name
//! ([`MoveStore::open_intents`], [`MoveStore::done_mappings`]).

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::ser::SerializeSeq as _;
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

use crate::error::Result;
use crate::file_identity::FileNumber;
use crate::fs_ops;
use crate::move_volume::{RootFields, RootVolume};
use crate::sidecar_store::{Outcome, SidecarStore, StrictRead};
use crate::workspace::RECOVERY_RECORD_LIMIT;

/// The directory of the editor store that holds each move's record.
const MOVES: &str = "moves";

/// The directory of the editor store that holds the held envelopes.
const MOVES_HELD: &str = "moves-held";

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SourceKind {
    Document,
    Drawing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SourceState {
    Clean,
    Dirty,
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

/// Which file of the editor store a part is. The parts of one path sort in
/// this sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PartKind {
    Lineage,
    Tail,
    Document,
    Journal,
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
fn is_id(text: &str) -> bool {
    unhex::<16>(text).is_some()
}

/// Whether `name` is one path component spelled as it is stored: not empty,
/// not `.` or `..`, and holding no separator.
fn is_component(name: &str) -> bool {
    fs_ops::validate_rel(name)
        .is_ok_and(|path| path.iter().count() == 1 && path.as_os_str() == name)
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
            let volume = &unix.volume;
            if unix.fs == "apfs" && volume.fsid.is_some() {
                return Err("an apfs volume is named by an fsid");
            }
            if unix.fs != "apfs" && volume.uuid.is_some() {
                return Err("an ext4 or btrfs volume is named by a uuid");
            }
            let word = |word: &String| {
                decimal::parse(word).is_some_and(|word| u32::try_from(word).is_ok())
            };
            if !volume.fsid.iter().flatten().all(word) {
                return Err("an fsid word is not a canonical 32-bit decimal");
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

    let made = [
        wire.private_leaf.as_deref(),
        wire.probe_leaf.as_deref(),
        spare.map(|spare| spare.leaf.as_str()),
    ];
    if !made.into_iter().flatten().all(fs_ops::is_made_temp_name) {
        return Err("a private name is not one the atomic writer makes");
    }
    let plain = [wire.beside.as_deref(), wire.lineage_tmp.as_deref()];
    let plain = plain.into_iter().flatten();
    let tmps = wire.aliases.iter().map(|alias| alias.tmp.as_str());
    if !plain.chain(tmps).all(is_component) {
        return Err("a name beside or between is not one path component");
    }

    let root = root_of(identity);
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
                    root: root.clone(),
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
                || wire.beside.is_some();
            if private {
                return Err("a done record names a private entry");
            }
        }
    }
    Ok(landed)
}

/// The root a record's identity names ([`RootFields`]), or `None` for a
/// record of the Unix shape that names no volume, by neither an fsid nor a
/// UUID: no live root is ever that record's.
fn root_of(identity: &IdentityWire) -> Option<RootFields> {
    match identity {
        IdentityWire::Unix(unix) => {
            let word = |word: &String| u32::try_from(decimal::parse(word)?).ok();
            let volume = match (&unix.volume.fsid, &unix.volume.uuid) {
                (Some([low, high]), None) => RootVolume::Fsid([word(low)?, word(high)?]),
                (None, Some(uuid)) => RootVolume::Uuid(uuid.clone()),
                _ => return None,
            };
            Some(RootFields {
                fs: unix.fs.clone(),
                root_id: unix.root_ino.to_string(),
                volume,
                subvol: unix.subvol,
            })
        }
        IdentityWire::Windows(windows) => Some(RootFields {
            fs: windows.fs.clone(),
            root_id: windows.root_id.clone(),
            volume: RootVolume::Guid {
                guid: windows.volume_guid.clone(),
                serial: windows.serial,
            },
            subvol: None,
        }),
    }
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
    let mut debts = Vec::with_capacity(wire.private_pending.len());
    for debt in wire.private_pending {
        // As it is stored: the components joined by `/`, none empty, `.` or `..`.
        let stored = fs_ops::validate_rel(&debt.path).map(|rel| fs_ops::rel_path_text(&rel));
        if !stored.is_ok_and(|stored| stored == debt.path) {
            return Err("a private name's path is not a relative path as it is stored");
        }
        let leaf = debt.path.rsplit('/').next();
        if debt.role != PrivateRole::Beside && !leaf.is_some_and(fs_ops::is_made_temp_name) {
            return Err("a private name is not one the atomic writer makes");
        }
        let witness = debt.witness.as_ref();
        if witness.is_some_and(|stamp| stamp.number(&open.wire.src_identity).is_none()) {
            return Err("a witness is not of its identity's shape");
        }
        debts.push(PrivateDebt {
            path: debt.path,
            role: debt.role,
            witness: debt.witness,
        });
    }
    let mut paths = Vec::with_capacity(wire.paths.len());
    for held in wire.paths {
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
    /// The root the record was written under, or `None` where the record
    /// names no volume, which no live root matches.
    pub(crate) root: Option<RootFields>,
}

impl Landed {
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
    /// The mapping of the done record `done`; `None` for a record that is
    /// not done.
    fn of(done: &MoveIntent) -> Option<Self> {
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

/// One path a held envelope holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldPath {
    /// The path at the move's source, relative to the workspace root.
    pub path: String,
    /// The same file's path at the move's destination.
    pub new_path: String,
    /// How far the path's release has come.
    pub phase: HeldPhase,
    /// The draft the path's unsaved text was kept as, once it is.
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
    /// occupant nothing proves to be the move's own.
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
            if fs_ops::is_made_temp_name(&name) {
                continue;
            }
            let rel = format!("{dir}/{name}");
            let decoded = if !is_record_name(&name) {
                Decoded::Malformed("its name is not that of a record")
            } else {
                match store.read_strict(&rel, RECOVERY_RECORD_LIMIT) {
                    Ok(StrictRead::Bytes(bytes)) if dir == MOVES => {
                        decode(&bytes).map(Found::Intent)
                    }
                    Ok(StrictRead::Bytes(bytes)) => decode_held(&bytes).map(Found::Held),
                    Ok(StrictRead::Absent) => continue,
                    Ok(StrictRead::NotRegular(_)) => Decoded::Malformed("it is not a regular file"),
                    Ok(StrictRead::OverBound { .. }) => {
                        Decoded::Malformed("it is longer than a record may be")
                    }
                    Err(error) => {
                        tracing::warn!(file = rel, %error, "a move record cannot be read");
                        scan.unreadable.push(rel);
                        continue;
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
                    continue;
                }
            };
            let named_for = match &found {
                Found::Intent(intent) => intent.intent_id(),
                Found::Held(held) => held.intent_id(),
            };
            if record_name(named_for) != name {
                tracing::warn!(file = rel, "a move record is not named for its intent");
                scan.unreadable.push(rel);
                continue;
            }
            match found {
                Found::Intent(intent) if intent.is_done() => scan.dones.push(intent),
                Found::Intent(intent) => scan.opens.push(intent),
                Found::Held(held) => scan.held.push(held),
            }
        }
    }
    scan
}

/// What in `store` stands for a move that is not done, by store-relative
/// name: the file of each open record and of each held envelope, and then
/// what could not be read ([`Scan::unreadable`]).
pub(crate) fn unresolved_in(store: &SidecarStore) -> (Vec<String>, Vec<String>) {
    let scan = scan_in(store);
    let opens = scan.opens.iter().map(MoveIntent::intent_id);
    let held = scan.held.iter().map(HeldMove::intent_id);
    let records = opens
        .map(|id| format!("{MOVES}/{}", record_name(id)))
        .chain(held.map(|id| format!("{MOVES_HELD}/{}", record_name(id))))
        .collect();
    (records, scan.unreadable)
}

/// The records of a workspace's moves, in its editor store
/// ([`Workspace::editor_sessions`](crate::Workspace::editor_sessions)):
/// `moves/` and `moves-held/` there. One value serves a workspace for as
/// long as it is open ([`Workspace::move_store`](crate::Workspace::move_store)).
pub struct MoveStore {
    records: Arc<SidecarStore>,
}

impl MoveStore {
    /// The move records kept in `records`. Nothing is read or written, and
    /// no directory is made.
    pub(crate) fn open(records: Arc<SidecarStore>) -> Self {
        Self { records }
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
    /// name the file synced. A held envelope or a done record whose barrier
    /// did not succeed is answered as uncertain, never left out. The call
    /// writes no record, makes no directory and removes nothing. Every
    /// failure to read is named in the answer, so the call answers `Ok` for
    /// whatever the store holds.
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
    /// records of one directory share its syncs.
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
        let mut answers = prove(MOVES, &moves);
        answers.extend(prove(MOVES_HELD, &held));
        answers
    }
}

#[cfg(test)]
#[path = "move_intent_tests.rs"]
mod tests;

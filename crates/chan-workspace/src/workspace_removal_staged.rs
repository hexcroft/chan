// The cross-device half of the removal facade. A source whose folder is on
// another device than its trash cannot be renamed into it, so it is copied
// into a stage beside the trash, the copy is published as the trash entry
// while the original waits under its hidden name, the original is checked
// against the copy, and only what checks out is removed, a few entries per
// call, with whatever stays given a visible name again.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[cfg(any(test, feature = "test-hooks"))]
use super::removal_hooks::{self, Step};
use super::{
    discard_refused, drifted, entry_error, open_entry, Removal, RemovalContent, RemovalFailure,
    RemovalIssued, RemovalMode, RemovalPlan, RemovalReservation, Workspace,
};
use crate::error::{ChanError, Result};
use crate::file_identity::{
    dir_at, dir_node, file_at, file_of_handle, pass_dir_at, FileId, FileStamp, NodeId, NodeStamp,
};
use crate::fs_ops;
use crate::no_replace;
use crate::rooted_fs::{move_to_free_name, move_to_free_sibling, RootedFs};
use crate::trash::{self, PAYLOAD, STAGED_FILE};
use crate::workspace::BINARY_STREAM_CHUNK_SIZE;

/// The one `staged.json` layout this build reads and writes.
const STAGED_VERSION: u32 = 1;

/// How many folder handles of an original one call keeps open at once. Past
/// it every one is closed, and the next look opens what it needs again by
/// the recorded identities, so an original of any size stays within the
/// process's descriptor limit.
const FOLDERS_HELD: usize = 64;

/// How much older than the start of its hash a file's modification time
/// must be for its marks to prove it unchanged. A filesystem with coarse
/// timestamps (FAT keeps 2 s, HFS+ and ext4 with small inodes 1 s) gives a
/// write in the same tick as the hash the marks the hash saw, so a file
/// modified this recently, or with a time ahead of the clock, is never
/// verified by its marks; as git does with a racily clean index entry.
const RACY_STAMP: Duration = Duration::from_secs(2);

/// A cross-device removal [`Workspace::stage_removal`] staged: its source
/// copied into a stage outside the trash, every file synced and read back,
/// and the copy described in the entry's `staged.json`, with nothing in the
/// workspace changed. [`Workspace::remove_staged`] publishes it and
/// [`Workspace::discard_staged`] gives it up. It holds no handle and does
/// nothing when dropped: one dropped unpublished leaves its stage and its
/// entry for the replay at the next open, which removes both.
pub struct StagedRemoval {
    reservation: RemovalReservation,
    stage: PathBuf,
    /// The stage's `payload` as the copy made it, by identity: what
    /// [`Workspace::remove_staged`] requires the name to hold still.
    payload: NodeId,
    manifest: Manifest,
    left_behind: Vec<String>,
}

impl fmt::Debug for StagedRemoval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StagedRemoval")
            .field("trash_id", &self.trash_id())
            .field("size", &self.size())
            .field("entries", &self.entry_count())
            .field("left_behind", &self.left_behind.len())
            .finish_non_exhaustive()
    }
}

impl StagedRemoval {
    /// The trash entry's id, the one [`Workspace::trash_list`] reports for
    /// the source once its removal is released.
    pub fn trash_id(&self) -> &str {
        self.reservation.id()
    }

    /// The bytes copied: the summed lengths of the regular files in the
    /// copy, as they were read.
    pub fn size(&self) -> u64 {
        self.manifest.size
    }

    /// The entries the copy holds, of every kind, the source itself
    /// included; 1 for a file.
    pub fn entry_count(&self) -> usize {
        self.manifest.entries.len()
    }

    /// The entries the copy left out, as workspace paths: FIFOs, sockets,
    /// devices, folders on another device than the source (mounts), entries
    /// that could not be read, names that are not UTF-8, and symlinks off
    /// Unix. They stay in the original, are never removed, and end in the
    /// part of it that stays visible.
    pub fn left_behind(&self) -> &[String] {
        &self.left_behind
    }
}

/// The verdicts of a cross-device removal's last check, one per entry of its
/// copy's manifest, and what the original holds that the manifest does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovalCheck {
    /// Entries the original holds as the copy has them, by identity and, for
    /// a file, by both SHA-256 digests; with the entries gone from the
    /// original, which leave nothing to remove, the ones this removal
    /// removed included.
    pub verified: usize,
    /// Files whose original or copy differs from what was copied, not yet
    /// copied again ([`Workspace::recopy_drifted`]).
    pub drifted: usize,
    /// Entries no check can show equal to their copy: a file that differs
    /// after its one copy again, or that changed while it was copied again,
    /// another file, or anything else, at a copied file's name, a folder or
    /// a symlink that is not the one copied or whose copy the payload does
    /// not hold as staged, an entry the check cannot read, or one with no
    /// digest to compare. Never removed, and never copied again.
    pub uncertain: usize,
    /// Entries of the original the manifest does not have: made since the
    /// copy, left behind by it, or put at the name of an entry this removal
    /// already removed. Never removed.
    pub extra: usize,
}

impl RemovalCheck {
    /// The check of a removal that owes none.
    const NONE: Self = Self {
        verified: 0,
        drifted: 0,
        uncertain: 0,
        extra: 0,
    };
}

/// What one [`Workspace::remove_verified`] call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovalProgress {
    /// Entries of the original this call removed.
    pub removed: usize,
    /// Entries no call has tried yet, counted as entries whatever each
    /// costs: the verified ones, and the ones the last check found under
    /// their private names, which a call settles; 0 ends the batches.
    pub remaining: usize,
}

/// Where [`Workspace::release_leftovers`] left the original of a
/// cross-device removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemovalRelease {
    /// Nothing of it is left: no entry has the hidden name.
    Complete,
    /// What was left under the hidden name is at this workspace path now:
    /// the first free name beside the source's, never the source's own
    /// (`<stem> copy<ext>`, `<stem> copy 2<ext>`, ...), so the part kept is
    /// never read as the entry that was deleted.
    KeptAs(String),
}

/// A cross-device removal past its publication, carried by its
/// [`RemovalIssued`]: its entry and the hidden name of its original, the
/// folder that holds that name by identity, the copy's manifest with each
/// entry's verdict and the files copied again, and the deletion time its
/// `meta.json` records.
pub(super) struct Published {
    entry: PathBuf,
    tombstone: String,
    parent: NodeId,
    manifest: Manifest,
    pub(super) deleted_at: i64,
}

impl fmt::Debug for Published {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Published")
            .field("tombstone", &self.tombstone)
            .field("entries", &self.manifest.entries.len())
            .field("check", &self.manifest.counts())
            .field("remaining", &self.manifest.removable)
            .field("deleted_at", &self.deleted_at)
            .finish_non_exhaustive()
    }
}

/// A copy's manifest: what `staged.json` records, and what a removal learns
/// of each entry as it goes.
#[derive(Clone, Debug)]
struct Manifest {
    is_dir: bool,
    /// The summed lengths of the regular files as they were copied.
    size: u64,
    /// Every entry, the source first and each folder before what it holds.
    entries: Vec<Tracked>,
    /// Each entry's position in `entries`, by its path.
    index: HashMap<String, usize>,
    /// Positions in `entries`, deepest first: the order of removal, every
    /// entry before the folder that holds it.
    order: Vec<usize>,
    /// The next position in `order` a removal looks at.
    cursor: usize,
    /// Entries no removal has tried since the last check: the verified
    /// ones, and the ones to settle under their private names.
    removable: usize,
    /// Extra entries the last check found.
    extra: usize,
}

/// One entry of a copy, by its path below the source (`""` for the source
/// itself, components joined by `/`).
#[derive(Clone, Debug)]
struct Tracked {
    path: String,
    kind: Kind,
    verdict: Verdict,
    /// A verified file's identity and marks as the last check read them
    /// from the handle it hashed, before and after the hash: what a removal
    /// requires the file at its name to be, whole.
    look: Option<FileId>,
    recopy: Recopy,
    attempt: Attempt,
    /// What is under the entry's private name, as the last check found it
    /// or as a removal that could not give it its name back left it.
    aside: Aside,
}

#[derive(Clone, Debug)]
enum Kind {
    /// A regular file: its identity and marks from its handle before its
    /// first byte was read, the SHA-256 of the bytes copied, whether the
    /// marks moved before its last byte was, and how many bytes were copied.
    File {
        stamp: FileId,
        sha256: Option<[u8; 32]>,
        drifted: bool,
        copied: u64,
    },
    /// A folder, by its identity, and its copy's: the folder the stage made
    /// for it, which the payload must hold at its path for the original to
    /// be removed.
    Folder { node: NodeId, copy: NodeId },
    /// A symlink, by what it points to.
    Symlink { target: String },
}

/// What the last check found of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Unchecked,
    Verified,
    /// Absent from the original: nothing to remove.
    Gone,
    Drifted,
    Uncertain,
}

/// A file's one copy again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recopy {
    /// Not taken.
    Due,
    /// Taken: the marks of the file under the hidden name before its first
    /// byte, the SHA-256 and the length of the bytes copied.
    Done {
        stamp: FileId,
        sha256: [u8; 32],
        len: u64,
    },
    /// Begun and not finished; nothing of it can be compared.
    Spent,
}

/// What an entry's private name ([`aside_name`]) holds: what a removal that
/// stopped between its move aside and its unlink left there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Aside {
    /// Nothing.
    None,
    /// The file the copy was made of, proven there by the last check, with
    /// the marks its handle had under that name.
    File(FileId),
    /// The symlink copied, proven there by the last check, by identity.
    Link(NodeId),
    /// Any other entry, or one no check has looked at there.
    Other,
}

/// What removals did with a verified entry since the last check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attempt {
    Untried,
    /// Tried and left: its identity no longer matched, or a folder was not
    /// empty.
    Kept,
    Removed,
}

/// What a file's check compares it with.
enum Expected {
    /// The marks and digest the file and its copy must have, and the
    /// verdict of a file that does not.
    Compare {
        stamp: FileId,
        sha256: [u8; 32],
        mismatch: Verdict,
    },
    /// No comparison is possible: this is the verdict.
    Verdict(Verdict),
}

impl Tracked {
    fn new(path: impl Into<String>, kind: Kind) -> Self {
        Self {
            path: path.into(),
            kind,
            verdict: Verdict::Unchecked,
            look: None,
            recopy: Recopy::Due,
            attempt: Attempt::Untried,
            aside: Aside::None,
        }
    }

    fn removable(&self) -> bool {
        self.verdict == Verdict::Verified && self.attempt == Attempt::Untried
    }

    /// Whether the entry waits under its private name for a removal to
    /// settle it, untried since the last check.
    fn settles(&self) -> bool {
        self.aside != Aside::None && self.attempt == Attempt::Untried
    }

    /// Whether a removal has yet to try the entry: to remove it, or to
    /// settle it.
    fn pending(&self) -> bool {
        self.removable() || self.settles()
    }

    /// Whether a copy again may replace this file's copy: it is drifted,
    /// and no removal took its original, whose copy is the only one by then.
    fn recopies(&self) -> bool {
        self.verdict == Verdict::Drifted && self.attempt != Attempt::Removed
    }

    /// The namespace operations its removal makes: the move aside and the
    /// unlink of a file or a symlink, the `rmdir` of a folder.
    fn removal_cost(&self) -> usize {
        match self.kind {
            Kind::Folder { .. } => 1,
            Kind::File { .. } | Kind::Symlink { .. } => 2,
        }
    }

    /// The file the stage copied, by identity; `None` for another kind.
    fn staged_node(&self) -> Option<NodeId> {
        match &self.kind {
            Kind::File { stamp, .. } => Some(stamp.node()),
            _ => None,
        }
    }

    /// What a check of this file compares. A file copied again is compared
    /// with that copy, and one that differs from it is uncertain, never
    /// drifted, so no file is ever copied a third time.
    fn expected(&self) -> Expected {
        let Kind::File {
            stamp,
            sha256,
            drifted,
            ..
        } = &self.kind
        else {
            return Expected::Verdict(Verdict::Uncertain);
        };
        match self.recopy {
            Recopy::Done { stamp, sha256, .. } => Expected::Compare {
                stamp,
                sha256,
                mismatch: Verdict::Uncertain,
            },
            Recopy::Spent => Expected::Verdict(Verdict::Uncertain),
            Recopy::Due if *drifted => Expected::Verdict(Verdict::Drifted),
            Recopy::Due => match sha256 {
                Some(sha256) => Expected::Compare {
                    stamp: *stamp,
                    sha256: *sha256,
                    mismatch: Verdict::Drifted,
                },
                None => Expected::Verdict(Verdict::Uncertain),
            },
        }
    }

    /// Whether `found`, a look at this file's original now, is the file
    /// whose marks `stamp` are: with every mark equal, the change time
    /// included, which no program can set back. The one exception is the
    /// stage's marks of a file removed alone, which was renamed to its
    /// hidden name after them, a rename that moves its change time: those
    /// are compared without it.
    fn unwritten(&self, stamp: &FileId, found: &FileId) -> bool {
        if self.path.is_empty() && self.recopy == Recopy::Due {
            stamp.same_file_unwritten(found)
        } else {
            stamp == found
        }
    }

    fn record(&self) -> EntryRecord {
        let mut record = EntryRecord {
            path: self.path.clone(),
            kind: KindRecord::Dir,
            stamp: None,
            node: None,
            copy: None,
            sha256: None,
            target: None,
            drifted: false,
        };
        match &self.kind {
            Kind::File {
                stamp,
                sha256,
                drifted,
                ..
            } => {
                record.kind = KindRecord::File;
                record.stamp = Some((*stamp).into());
                record.sha256 = sha256.map(|digest| hex(&digest));
                record.drifted = *drifted;
            }
            Kind::Folder { node, copy } => {
                record.node = Some((*node).into());
                record.copy = Some((*copy).into());
            }
            Kind::Symlink { target } => {
                record.kind = KindRecord::Symlink;
                record.target = Some(target.clone());
            }
        }
        record
    }
}

impl Manifest {
    fn new(is_dir: bool, size: u64, entries: Vec<Tracked>) -> Self {
        let index = entries
            .iter()
            .enumerate()
            .map(|(position, tracked)| (tracked.path.clone(), position))
            .collect();
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by_key(|&position| std::cmp::Reverse(depth(&entries[position].path)));
        Self {
            is_dir,
            size,
            entries,
            index,
            order,
            cursor: 0,
            removable: 0,
            extra: 0,
        }
    }

    /// The folder at `path` by its identity, when the manifest has one there.
    fn folder_node(&self, path: &str) -> Option<NodeId> {
        match self.entries[*self.index.get(path)?].kind {
            Kind::Folder { node, .. } => Some(node),
            _ => None,
        }
    }

    /// Whether the copy is of the source `plan` recorded: the same kind and
    /// the same entry.
    fn is_of(&self, plan: &RemovalPlan) -> bool {
        match self.entries.first().map(|tracked| &tracked.kind) {
            Some(Kind::Folder { node, .. }) => plan.is_folder() && *node == plan.look.node(),
            Some(Kind::File { stamp, .. }) => !plan.is_folder() && stamp.node() == plan.look.node(),
            _ => false,
        }
    }

    /// The summed lengths of the files the payload holds now: the copy's,
    /// with each file copied again counted at its new length.
    fn payload_size(&self) -> u64 {
        self.entries.iter().fold(self.size, |size, tracked| {
            match (&tracked.kind, tracked.recopy) {
                (Kind::File { copied, .. }, Recopy::Done { len, .. }) => {
                    size.saturating_sub(*copied).saturating_add(len)
                }
                _ => size,
            }
        })
    }

    /// The entries a removal has yet to try.
    fn count_pending(&self) -> usize {
        self.entries
            .iter()
            .filter(|tracked| tracked.pending())
            .count()
    }

    fn counts(&self) -> RemovalCheck {
        let mut check = RemovalCheck {
            extra: self.extra,
            ..RemovalCheck::NONE
        };
        for tracked in &self.entries {
            match tracked.verdict {
                Verdict::Verified | Verdict::Gone => check.verified += 1,
                Verdict::Drifted => check.drifted += 1,
                Verdict::Uncertain => check.uncertain += 1,
                Verdict::Unchecked => {}
            }
        }
        check
    }

    /// Write the manifest as the entry's `staged.json`, synced, through
    /// [`fs_ops::atomic_write`].
    fn write(&self, entry_dir: &Path) -> Result<()> {
        let record = StagedRecord {
            version: STAGED_VERSION,
            is_dir: self.is_dir,
            size: self.size,
            entries: self.entries.iter().map(Tracked::record).collect(),
        };
        let bytes =
            serde_json::to_vec_pretty(&record).map_err(|error| ChanError::Io(error.to_string()))?;
        fs_ops::atomic_write(&entry_dir.join(STAGED_FILE), &bytes)
            .map_err(|error| ChanError::Io(format!("trash entry {}: {error}", entry_dir.display())))
    }

    /// The entry's `staged.json`, when it reads, parses and describes a
    /// copy this build can check: its version, the source first and of the
    /// kind it says, every other path of plain names below a folder listed
    /// before it, no path twice, a file with its marks and a folder with its
    /// identity and its copy's. Anything else is `None`, which removes
    /// nothing.
    fn read(entry_dir: &Path) -> Option<Self> {
        let raw = std::fs::read(entry_dir.join(STAGED_FILE)).ok()?;
        let record: StagedRecord = serde_json::from_slice(&raw).ok()?;
        if record.version != STAGED_VERSION {
            return None;
        }
        let mut folders = HashSet::new();
        let mut entries = Vec::with_capacity(record.entries.len());
        for (position, entry) in record.entries.into_iter().enumerate() {
            let source = position == 0;
            if source != entry.path.is_empty() {
                return None;
            }
            let placed = source
                || (record.is_dir
                    && plain_path(&entry.path)
                    && folders.contains(split(&entry.path).0));
            if !placed {
                return None;
            }
            let kind = match entry.kind {
                KindRecord::File => {
                    let stamp: FileId = entry.stamp?.into();
                    Kind::File {
                        stamp,
                        sha256: entry.sha256.as_deref().and_then(unhex),
                        drifted: entry.drifted,
                        copied: stamp.len(),
                    }
                }
                KindRecord::Dir => {
                    folders.insert(entry.path.clone());
                    Kind::Folder {
                        node: entry.node?.into(),
                        copy: entry.copy?.into(),
                    }
                }
                KindRecord::Symlink => Kind::Symlink {
                    target: entry.target?,
                },
            };
            if source
                && !matches!(
                    (&kind, record.is_dir),
                    (Kind::Folder { .. }, true) | (Kind::File { .. }, false)
                )
            {
                return None;
            }
            entries.push(Tracked::new(entry.path, kind));
        }
        if entries.is_empty() {
            return None;
        }
        let manifest = Self::new(record.is_dir, record.size, entries);
        (manifest.index.len() == manifest.entries.len()).then_some(manifest)
    }
}

/// `staged.json` as it is on disk: `{"version":1,"is_dir":bool,"size":u64,
/// "entries":[...]}`, the source first with the path `""`.
#[derive(Serialize, Deserialize)]
struct StagedRecord {
    version: u32,
    is_dir: bool,
    size: u64,
    entries: Vec<EntryRecord>,
}

/// One entry of `staged.json`: `{"path":"sub/x.md","kind":"file","stamp":
/// {...},"sha256":"<hex>"}` for a file (with `"drifted":true` when its marks
/// moved while it was copied), `{"path":"sub","kind":"dir","node":{...},
/// "copy":{...}}` for a folder (its identity and its copy's), `{"path":"l",
/// "kind":"symlink","target":"..."}` for a symlink.
#[derive(Serialize, Deserialize)]
struct EntryRecord {
    path: String,
    kind: KindRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<FileStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<NodeStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copy: Option<NodeStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    drifted: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KindRecord {
    File,
    Dir,
    Symlink,
}

impl Workspace {
    /// Copy the source of the cross-device removal `plan` planned under
    /// `reservation` into a stage ([`StagedRemoval`]), writing nothing in the
    /// workspace. The caller holds what keeps the source still for a copy,
    /// and nothing that waits on its bytes. A
    /// [`SameDevice`](RemovalMode::SameDevice) reservation, an unproven one
    /// and one that is not the plan's own are refused with `Io`, the
    /// reservation discarded.
    ///
    /// The source is opened through the handle of the folder that holds it,
    /// which must be the folder the plan recorded, as the entry the plan
    /// recorded: a folder by its identity, following no link; a file looked
    /// at, then opened without following a link, its handle the same file.
    /// Anything else is the write conflict with no time. It is copied into
    /// `<metadata root>/trash-staging/<id>/payload`, outside the trash, so no
    /// sweep reads the stage as an entry:
    ///
    /// - folders, `.git`, `.chan` and `.hg` included, listed in name order,
    ///   each made, given its source's permission bits on Unix once what it
    ///   holds is made (so a read-only folder is filled first), and then
    ///   synced; the walk keeps its own list of folders to copy rather than
    ///   a call per level, and reopens a folder by the identity it recorded
    ///   when its handle was closed, so the depth of a tree costs neither
    ///   stack nor descriptors past a bounded set;
    /// - regular files streamed into the stage with their SHA-256, each
    ///   given its source's permission bits on Unix, synced and then read
    ///   back whole against that digest (`Io` on a mismatch); each file's
    ///   identity and marks are read from its handle before its first byte
    ///   and again after its last, and a change marks the file drifted in
    ///   the manifest, which is no failure. No more is read of a file than
    ///   the length its handle had before its first byte, so a file that
    ///   grows while it is copied ends its copy there, drifted, rather than
    ///   hold the stage for as long as it grows;
    /// - symlinks made again as symlinks with their target on Unix;
    /// - everything else left out and named in
    ///   [`left_behind`](StagedRemoval::left_behind).
    ///
    /// `cancelled` is asked before each entry and each chunk, of a copy and
    /// of its read back (`Cancelled`). Then the manifest is written once as
    /// the entry's `staged.json`, synced: its `version`, `is_dir`, `size`
    /// and `entries`, each with its `path`, `kind`, and a file's `stamp` and
    /// `sha256`, a folder's `node` and its copy's (`copy`) or a symlink's
    /// `target`. The stage's payload is recorded by its identity, which
    /// [`remove_staged`](Self::remove_staged) checks. A failure, or a
    /// cancel, removes the stage and the entry before answering.
    pub fn stage_removal(
        &self,
        plan: &RemovalPlan,
        reservation: RemovalReservation,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedRemoval> {
        if reservation.mode() != RemovalMode::CrossDevice || !reservation.proven {
            return Err(self.refuse_stage(
                reservation,
                None,
                ChanError::Io("a removal on one device moves its source without a stage".into()),
            ));
        }
        if plan.path != reservation.intent.source_path {
            return Err(self.refuse_stage(
                reservation,
                None,
                ChanError::Io("the removal plan was not made for this reservation".into()),
            ));
        }
        let stage = trash::staging_root(&self.paths.root).join(reservation.id());
        let copied = self.copy_to_stage(plan, &stage, cancelled).and_then(
            |(manifest, left_behind, payload)| {
                manifest.write(&reservation.entry)?;
                Ok((manifest, left_behind, payload))
            },
        );
        let (manifest, left_behind, payload) = match copied {
            Ok(copied) => copied,
            Err(error) => return Err(self.refuse_stage(reservation, Some(&stage), error)),
        };
        #[cfg(any(test, feature = "test-hooks"))]
        if let Ok(rel_path) = self.rel(&plan.path) {
            removal_hooks::run(&self.root().join(rel_path), Step::Staged);
        }
        Ok(StagedRemoval {
            reservation,
            stage,
            payload,
            manifest,
            left_behind,
        })
    }

    /// The copy of [`stage_removal`](Self::stage_removal), answering its
    /// manifest, what it left out, and the stage's payload by its identity.
    fn copy_to_stage(
        &self,
        plan: &RemovalPlan,
        stage: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(Manifest, Vec<String>, NodeId)> {
        let rel_path = self.rel(&plan.path)?;
        let (parent, leaf) = self.fs.removal_parent(&rel_path)?;
        let mapped = |error| fs_ops::map_cap_err(error, &rel_path);
        if dir_node(&parent).map_err(mapped)? != plan.look.parent() {
            return Err(drifted());
        }
        std::fs::create_dir_all(stage).map_err(|error| stage_error(stage, error))?;
        let mut copy = StageCopy {
            source: &plan.path,
            device: plan.look.node(),
            entries: Vec::new(),
            left_behind: Vec::new(),
            size: 0,
            cancelled,
            #[cfg(test)]
            abs: self.root().join(&rel_path),
        };
        let payload = stage.join(PAYLOAD);
        if plan.is_folder() {
            let dir = pass_dir_at(&parent, leaf, plan.look.node())
                .map_err(mapped)?
                .ok_or_else(drifted)?;
            let names = list_names(&dir).map_err(mapped)?;
            copy.tree(dir, names, &payload, plan.look.node())?;
        } else {
            let looked = file_at(&parent, leaf).map_err(mapped)?;
            if looked.map(|file| file.node()) != Some(plan.look.node()) {
                return Err(drifted());
            }
            let file = open_to_read(&parent, leaf)
                .map_err(mapped)?
                .ok_or_else(drifted)?;
            let before = file_of_handle(&file)
                .map_err(mapped)?
                .filter(|before| before.node() == plan.look.node())
                .ok_or_else(drifted)?;
            copy.file(file, before, "", &payload)?;
        }
        sync_folder(stage)?;
        let sealed = open_entry(stage)
            .and_then(|stage_dir| payload_node(&stage_dir, plan.is_folder()))
            .map_err(|error| stage_error(stage, error))?
            .ok_or_else(|| {
                ChanError::Io(format!(
                    "trash staging {}: the copy is not where it was made",
                    stage.display()
                ))
            })?;
        Ok((
            Manifest::new(plan.is_folder(), copy.size, copy.entries),
            copy.left_behind,
            sealed,
        ))
    }

    /// Refuse a removal before or while it is staged: the stage, when one
    /// was begun, and the reservation are discarded, each failure logged,
    /// and `error` is the answer.
    fn refuse_stage(
        &self,
        reservation: RemovalReservation,
        stage: Option<&Path>,
        error: ChanError,
    ) -> ChanError {
        if let Some(stage) = stage {
            remove_stage(stage);
        }
        if let Err(discard) = self.discard_removal(reservation) {
            tracing::warn!(
                %discard,
                "remove: a refused stage's trash entry is left for the replay",
            );
        }
        error
    }

    /// Give up `staged` before it is published: its stage is removed, then
    /// its trash entry with its intent, its marker and its `staged.json`, as
    /// [`discard_removal`](Self::discard_removal) removes one. An error is
    /// the first failure; what it left is removed by the replay at the next
    /// open.
    pub fn discard_staged(&self, staged: StagedRemoval) -> Result<()> {
        let StagedRemoval {
            reservation, stage, ..
        } = staged;
        let staging = trash::remove_stage_tree(&stage).map_err(|error| stage_error(&stage, error));
        let entry = self.discard_removal(reservation);
        staging.and(entry)
    }

    /// Publish `staged`, the copy of the source `plan` planned
    /// ([`RemovalIssued`]), or refuse it ([`RemovalFailure`]), either way
    /// spending it. The caller holds the tree still for a folder, and the
    /// source for a file. A stage that is not of the plan's source is
    /// refused before anything is touched (`Io`, the content
    /// [`InPlace`](RemovalContent::InPlace), the entry discarded). Then the
    /// checks of [`remove_planned`](Self::remove_planned)
    /// (the root, the folder that holds the source, the source itself, a file
    /// by its entry and still a regular file), and the stage's own: its
    /// `payload` must be the folder or the file the copy made, by identity,
    /// so nothing put in its place is published (else the write conflict
    /// with no time, `InPlace`, the entry discarded and the stage left as
    /// every refusal leaves it). Then, through the handle of the checked
    /// folder:
    ///
    /// - the source, folder or file, is renamed to its hidden name by a
    ///   rename that refuses an existing name, and judged there by its
    ///   identity (another entry goes back, `WriteConflict`);
    /// - the stage's payload is renamed into the trash entry, one filesystem
    ///   under the chan home, by a rename that refuses an existing payload,
    ///   and judged there by the copy's identity once more, since the rename
    ///   takes whatever has the stage's name at that instant (another entry
    ///   goes back into the stage and the source back to its name,
    ///   `WriteConflict`);
    /// - `meta.json` is written with the manifest's kind and size;
    /// - the emptied stage is removed, a failure logged.
    ///
    /// The intent and the marker stay: the original waits under its hidden
    /// name for [`verify_removal`](Self::verify_removal), the answer is not
    /// complete, and a release that knows nothing of intents keeps the
    /// entry for the marker's sake until
    /// [`release_leftovers`](Self::release_leftovers) or the replay removes
    /// both. Its work is constant: it walks, hashes and sweeps nothing, and
    /// a refusal leaves the stage where it is.
    ///
    /// A refusal says where the content is ([`RemovalContent`]). A check or
    /// the first rename refused moves nothing: `InPlace`, the entry
    /// discarded. A judged entry that is not the source, or a refused
    /// placement, sends the hidden name back to the source's name, or the
    /// first free name beside it (`InPlace`, `MovedTo`), the entry
    /// discarded; where neither works the content is
    /// [`AtTombstone`](RemovalContent::AtTombstone), the intent and the
    /// marker kept for the replay. A refused `meta.json` is unlinked, the
    /// payload goes back into the stage, by a rename to a name only this
    /// removal owns, and the hidden name back as above;
    /// a payload that cannot leave the entry is
    /// [`InTrashForReplay`](RemovalContent::InTrashForReplay) with the
    /// original under its hidden name, and a hidden name with no free name
    /// to go to `AtTombstone` with the payload back in the stage, each with
    /// the intent and the marker kept, which the replay at the next open
    /// finishes. A stage whose entry was discarded is reclaimed by the next
    /// [`reserve_removal`](Self::reserve_removal), outside any lock of the
    /// caller's. The rename to the hidden name and the payload's rename into
    /// the entry each take a name only this removal owns
    /// (`no_replace::move_owned`), so neither leaves the source or the copy
    /// under a private name nothing records.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    pub fn remove_staged(
        &self,
        plan: &RemovalPlan,
        staged: StagedRemoval,
    ) -> std::result::Result<RemovalIssued, RemovalFailure> {
        let StagedRemoval {
            reservation,
            stage,
            payload: sealed,
            manifest,
            ..
        } = staged;
        if plan.path != reservation.intent.source_path || !manifest.is_of(plan) {
            return Err(self.refuse(
                reservation,
                ChanError::Io("the stage was not made for this removal plan".into()),
            ));
        }
        let (parent, rel_path) = match self.check_planned(plan) {
            Ok(checked) => checked,
            Err(error) => return Err(self.refuse(reservation, error)),
        };
        // The handles of the entry and the stage live only in this block,
        // so the entry is discarded, and the emptied stage removed, with
        // both closed: Windows does not remove a directory while a handle
        // opened without delete sharing, as cap-std opens every directory,
        // is open on it.
        let published = {
            let opened = open_entry(&reservation.entry)
                .map_err(|error| entry_error(&reservation.entry, error))
                .and_then(|entry| {
                    let stage_dir =
                        open_entry(&stage).map_err(|error| stage_error(&stage, error))?;
                    Ok((entry, stage_dir))
                });
            let (entry, stage_dir) = match opened {
                Ok(opened) => opened,
                Err(error) => return Err(self.refuse(reservation, error)),
            };
            #[cfg(any(test, feature = "test-hooks"))]
            removal_hooks::run(&self.root().join(&rel_path), Step::Checked);
            let removal = Removal {
                parent: &parent,
                entry: &entry,
                rel_path: &rel_path,
                #[cfg(any(test, feature = "test-hooks"))]
                hook_path: self.root().join(&rel_path),
            };
            let publication = Publication {
                removal: &removal,
                reservation: &reservation,
                stage_dir: &stage_dir,
                plan,
                sealed,
            };
            publication
                .judge_stage()
                .and_then(|()| publication.take_hidden_name())
                .and_then(|()| publication.place_payload())
                .and_then(|()| {
                    let deleted_at = trash::now_secs();
                    publication
                        .publish_meta(&manifest, deleted_at)
                        .map(|()| deleted_at)
                })
        };
        let deleted_at = match published {
            Ok(deleted_at) => deleted_at,
            Err(failure) => return Err(discard_refused(&reservation, failure)),
        };
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&self.root().join(&rel_path), Step::MetaPublished);
        if let Err(error) = std::fs::remove_dir(&stage) {
            tracing::warn!(
                stage = %stage.display(),
                %error,
                "remove: an emptied stage is left for the replay",
            );
        }
        Ok(RemovalIssued {
            trash_id: reservation.intent.trash_id.clone(),
            mode: RemovalMode::CrossDevice,
            path: plan.path.clone(),
            is_folder: plan.is_folder(),
            complete: false,
            staged: Some(Box::new(Published {
                entry: reservation.entry.clone(),
                tombstone: reservation.intent.tombstone.clone(),
                parent: plan.look.parent(),
                manifest,
                deleted_at,
            })),
        })
    }

    /// Check the original of the cross-device removal `issued` against its
    /// copy, setting each entry's verdict, and answer the verdicts of the
    /// whole manifest ([`RemovalCheck`]). It reads bytes, so the caller holds
    /// only what keeps the original still. A removal on one device owes no
    /// check and answers no verdicts.
    ///
    /// The folder that holds the hidden name must still be the one the plan
    /// recorded (else the write conflict with no time). The original is
    /// walked through its own handles, each folder opened from the one above
    /// it by the identity the copy recorded, following no link, and each
    /// entry of the manifest compared with the entry at its path:
    ///
    /// - a folder is verified while it is the folder the copy recorded and
    ///   the payload holds, at its path, the folder the stage made for it,
    ///   by identity, and uncertain otherwise;
    /// - a symlink is verified while it and its copy both point where the
    ///   copy recorded, compared as the exact strings they are and never as
    ///   paths (`x` is not `x/`), and uncertain otherwise;
    /// - a file is opened without following a link and verified while its
    ///   handle's marks, read before its bytes are hashed and again after,
    ///   are both the marks recorded (those of its copy again where it was
    ///   copied again), and the SHA-256 of the file in the original and of
    ///   its copy in the entry both equal the digest recorded. Every mark is
    ///   compared, the change time included, which no program can set back:
    ///   the files of a folder are not renamed, and a copy again reads its
    ///   marks under the hidden name. Only the stage's marks of a file
    ///   removed alone are compared without the change time, which the
    ///   rename to its hidden name moved. A file whose modification time is
    ///   not older than the start of its hash by 2 s, which a coarse
    ///   timestamp cannot tell from a write during the hash, is not
    ///   verified either. A file that is not is drifted, or uncertain once
    ///   it was copied again; a file marked drifted while it was staged is
    ///   drifted until it is copied again; a file with no digest to compare
    ///   is uncertain. Another file at the name (not the one copied, by
    ///   identity) and anything that is not a regular file are uncertain,
    ///   never drifted, so no copy again puts their bytes over the copy of
    ///   the file that was there. No more is hashed of the file or of its
    ///   copy than the length recorded, and one that holds more is not
    ///   verified. A verified file's marks are kept for its removal;
    /// - an entry absent from the original counts as verified: there is
    ///   nothing of it to remove. So does an entry this removal already
    ///   removed, whose copy is the only one: whatever has its name now is
    ///   another program's, counted as extra and left. An entry under a
    ///   folder that is not the one copied is uncertain.
    ///
    /// The check writes nothing in the original: it only reads. A file or
    /// a symlink found under the private name a removal takes it to
    /// ([`remove_verified`](Self::remove_verified)), where a removal that
    /// stopped between its move aside and its unlink left it, is judged
    /// there and left there: a file as the one the copy was made of, by its
    /// identity, length, modification time and both digests (the move aside
    /// moved its change time), a symlink by its target and its copy's, or as
    /// anything else. Either way its entry is still to settle: it counts in
    /// [`remaining`](RemovalProgress::remaining), the next
    /// [`remove_verified`](Self::remove_verified) settles it, and the name
    /// is not counted as extra.
    ///
    /// Entries in a verified folder that the manifest does not have are
    /// counted as extra; they are never removed. `cancelled` is asked before
    /// each entry and each chunk (`Cancelled`): every entry not yet checked
    /// stays unverified, and the entries verified before the cancel keep
    /// their verdicts and are what
    /// [`remaining`](RemovalProgress::remaining) counts. Each call starts
    /// the removal over: entries an earlier
    /// [`remove_verified`](Self::remove_verified) tried and left are tried
    /// again if they verify.
    pub fn verify_removal(
        &self,
        issued: &mut RemovalIssued,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RemovalCheck> {
        let Some(published) = issued.staged.as_deref_mut() else {
            return Ok(RemovalCheck::NONE);
        };
        let (parent, rel_path) = self.published_parent(&issued.path, published.parent)?;
        let tomb = Tombstone::new(&parent, &published.tombstone, &published.entry, &rel_path);
        #[cfg(any(test, feature = "test-hooks"))]
        let hook_path = self.root().join(&rel_path);
        let verifying = || {
            #[cfg(any(test, feature = "test-hooks"))]
            removal_hooks::run(&hook_path, Step::Verifying);
        };
        verify(&tomb, &mut published.manifest, &verifying, cancelled)?;
        Ok(published.manifest.counts())
    }

    /// Copy each drifted file of the cross-device removal `issued` again,
    /// from the original over its copy in the entry, and answer the verdicts
    /// of the whole manifest ([`RemovalCheck`]). The caller holds only what
    /// keeps the original still. A removal on one device answers no
    /// verdicts.
    ///
    /// Each file is opened in the original without following a link, its
    /// marks read from its handle before its first byte. The handle must be
    /// the file the stage copied, by identity, whatever the last check saw
    /// at the name: another file there is uncertain and its bytes are never
    /// put over the copy, which may be the only one of the file that was
    /// there. Its bytes, no more than the length those marks record, are
    /// streamed with their SHA-256 into a temporary beside its copy, under a
    /// name of this removal's own (its hidden name, `.recopy-` and the
    /// entry's place in the manifest), which is given the file's permission
    /// bits on Unix, synced and read back whole against that digest (`Io`
    /// on a mismatch). Only when the handle's marks after its last byte are
    /// the marks before its first is the temporary renamed over the copy;
    /// those marks and that digest then replace the ones the file is
    /// compared with, and the file is checked again as
    /// [`verify_removal`](Self::verify_removal) checks it: verified, or
    /// uncertain. Marks that moved while it was read leave the first copy
    /// in place and the file uncertain, as does a file that cannot be
    /// opened; a copy that fails is answered, the file uncertain too. A
    /// file copied again is never drifted again, so none is copied twice.
    /// Nothing but the copy is written: `staged.json` keeps the digests of
    /// the first copy, so the replay at the next open finds such a file
    /// changed and leaves it visible. `cancelled` is asked before each file
    /// and each chunk, of the copy, of its read back and of the check that
    /// follows (`Cancelled`): a cancel is never read as a file that differs.
    /// A file whose copy again was cancelled is still drifted and is copied
    /// by the next call; one cancelled in the check after its copy took the
    /// copy's place waits for the next check.
    pub fn recopy_drifted(
        &self,
        issued: &mut RemovalIssued,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<RemovalCheck> {
        let Some(published) = issued.staged.as_deref_mut() else {
            return Ok(RemovalCheck::NONE);
        };
        let (parent, rel_path) = self.published_parent(&issued.path, published.parent)?;
        let tomb = Tombstone::new(&parent, &published.tombstone, &published.entry, &rel_path);
        #[cfg(any(test, feature = "test-hooks"))]
        let hook_path = self.root().join(&rel_path);
        let recopying = || {
            #[cfg(any(test, feature = "test-hooks"))]
            removal_hooks::run(&hook_path, Step::Recopying);
        };
        recopy(&tomb, &mut published.manifest, &recopying, cancelled)?;
        Ok(published.manifest.counts())
    }

    /// Remove verified entries of the cross-device removal `issued`'s
    /// original, deepest first, so each folder comes after what it holds and
    /// the hidden name itself last ([`RemovalProgress`]), spending at most
    /// `batch` namespace operations: two for a file or a symlink, its move
    /// aside and its unlink, and one for a folder, its `rmdir`. A call
    /// always tries one entry, whatever `batch` is, and stops before an
    /// entry the rest of `batch` does not cover. The caller holds the tree
    /// shared for each call; no handle is kept between calls. A removal on
    /// one device has nothing to remove.
    ///
    /// Each entry is looked at again through the handle of its folder,
    /// opened from the hidden name by the identities the copy recorded, and
    /// removed only while it is still what was verified:
    ///
    /// - a file while a handle opened at its name without following a link
    ///   has every mark the check read from the handle it hashed, the change
    ///   time included; it is then taken to a private name in its folder,
    ///   opened there the same way, and unlinked only while it is that file
    ///   with that length and modification time (the move itself moves the
    ///   change time), so a file renamed onto the name between the look and
    ///   the unlink goes back to the name, or beside it, and is left;
    /// - a symlink while it points, byte for byte, where its copy does; it
    ///   is taken to its private name as a file is, and unlinked there only
    ///   while it is that same symlink with that target, so a file or
    ///   another link put at the name in between goes back and is left;
    /// - a folder by one `rmdir`, which removes no folder that holds
    ///   anything, while it is the folder the copy recorded and the payload
    ///   still holds the folder the stage made for it.
    ///
    /// The private name is the removal's hidden name, `.aside-` and the
    /// entry's place in the manifest, in the entry's own folder, taken by a
    /// rename that refuses an existing name: a process that dies between
    /// the move and the unlink leaves the entry under a name the next check,
    /// or the replay at the next open, finds. An entry the last check found
    /// there, or one a call could not give its name back, is settled by this
    /// call when its turn comes, for one operation of `batch`: unlinked
    /// where the check proved it the entry copied and it is still what the
    /// check saw there, else given its name back, or the first free name
    /// beside it, where the next check judges it.
    ///
    /// Anything else is left, never tried again before the next check, and
    /// no longer counted in [`remaining`](RemovalProgress::remaining). An
    /// unlink, a move or an `rmdir` refused for another reason is the
    /// answer, with that entry left.
    pub fn remove_verified(
        &self,
        issued: &mut RemovalIssued,
        batch: usize,
    ) -> Result<RemovalProgress> {
        let Some(published) = issued.staged.as_deref_mut() else {
            return Ok(RemovalProgress {
                removed: 0,
                remaining: 0,
            });
        };
        let (parent, rel_path) = self.published_parent(&issued.path, published.parent)?;
        let tomb = Tombstone::new(&parent, &published.tombstone, &published.entry, &rel_path);
        let removed = remove_batch(&tomb, &mut published.manifest, batch)?;
        #[cfg(any(test, feature = "test-hooks"))]
        if removed > 0 {
            removal_hooks::run(&self.root().join(&rel_path), Step::BatchRemoved);
        }
        Ok(RemovalProgress {
            removed,
            remaining: published.manifest.removable,
        })
    }

    /// Finish the cross-device removal `issued`, after any number of
    /// [`remove_verified`](Self::remove_verified) calls, none included, and
    /// after one that failed ([`RemovalRelease`]). The caller holds the tree
    /// shared. A removal on one device is already complete.
    ///
    /// First, every entry known to be under its private name is settled as
    /// [`remove_verified`](Self::remove_verified) settles one: the ones the
    /// last check found there, the ones a call could not give their names
    /// back, and, for a file removed alone, whatever a look finds under its
    /// private name beside the hidden one, which no check may have seen. So
    /// the answer is never complete while the source waits under a private
    /// name, and nothing kept keeps one. A settling refused is the answer.
    ///
    /// With nothing left under the hidden name, the removal is
    /// [`Complete`](RemovalRelease::Complete). Otherwise what is left there,
    /// whatever it holds, takes the first free name beside the source's,
    /// never the source's own (`<stem> copy<ext>`, `<stem> copy 2<ext>`,
    /// ...), by one rename that replaces nothing
    /// ([`KeptAs`](RemovalRelease::KeptAs)), so a caller never reads the part
    /// kept as the entry it deleted; that name is taken with no lock of the
    /// caller's on it, so only the rename's refusal of an existing name
    /// stands between it and a create of the same name. Then `meta.json` is
    /// written again when copies again changed the payload's size, keeping
    /// its deletion time; the marker goes; the intent goes last, which makes
    /// the entry an ordinary trash entry. A refused rename is the answer,
    /// with everything left for the replay at the next open; a later step
    /// that fails is logged, its marker keeping the intent for that replay.
    pub fn release_leftovers(&self, issued: RemovalIssued) -> Result<RemovalRelease> {
        let RemovalIssued { path, staged, .. } = issued;
        let Some(mut published) = staged else {
            return Ok(RemovalRelease::Complete);
        };
        let (parent, rel_path) = self.published_parent(&path, published.parent)?;
        let tomb = Tombstone::new(&parent, &published.tombstone, &published.entry, &rel_path);
        settle_left(&tomb, &mut published.manifest)?;
        let tombstone = Path::new(&published.tombstone);
        let release = match parent.symlink_metadata(tombstone) {
            Err(error) if error.kind() == ErrorKind::NotFound => RemovalRelease::Complete,
            Err(error) => {
                return Err(fs_ops::map_cap_err(
                    error,
                    &rel_path.with_file_name(tombstone),
                ))
            }
            Ok(_) => {
                let leaf = rel_path.file_name().unwrap_or_default();
                match move_to_free_sibling(&parent, tombstone, &parent, leaf) {
                    Ok(placed) => RemovalRelease::KeptAs(fs_ops::rel_path_text(
                        &rel_path.with_file_name(placed),
                    )),
                    Err(error) => {
                        return Err(ChanError::Io(format!(
                            "what is left of {path} cannot leave its hidden name: {error}"
                        )))
                    }
                }
            }
        };
        let manifest = &published.manifest;
        let size = manifest.payload_size();
        if size != manifest.size {
            if let Err(error) = trash::write_meta_at(
                &published.entry,
                &path,
                size,
                manifest.is_dir,
                published.deleted_at,
            ) {
                tracing::warn!(
                    entry = %published.entry.display(),
                    %error,
                    "remove: the size of a copied-again payload was not written",
                );
            }
        }
        if let Err(error) = trash::clear_marker(&published.entry) {
            tracing::warn!(
                entry = %published.entry.display(),
                %error,
                "remove: the marker and the intent of a released removal are left for the replay",
            );
        } else if let Err(error) = trash::clear_intent(&published.entry) {
            tracing::warn!(
                entry = %published.entry.display(),
                %error,
                "remove: the intent of a released removal is left for the replay",
            );
        }
        Ok(release)
    }

    /// The folder that holds the hidden name of the published removal of
    /// `path`, after the root's check, while it is the folder `parent` the
    /// plan recorded (else the write conflict with no time), and the
    /// source's validated path.
    fn published_parent(&self, path: &str, parent: NodeId) -> Result<(Dir, PathBuf)> {
        self.fs.ensure_root_available()?;
        let rel_path = self.rel(path)?;
        let (folder, _) = self.fs.removal_parent(&rel_path)?;
        if dir_node(&folder).map_err(|error| fs_ops::map_cap_err(error, &rel_path))? != parent {
            return Err(drifted());
        }
        Ok((folder, rel_path))
    }
}

/// The steps of [`Workspace::remove_staged`] past its checks.
struct Publication<'a> {
    removal: &'a Removal<'a>,
    reservation: &'a RemovalReservation,
    stage_dir: &'a Dir,
    plan: &'a RemovalPlan,
    /// The stage's payload as the copy made it.
    sealed: NodeId,
}

impl Publication<'_> {
    fn tombstone(&self) -> &Path {
        Path::new(self.reservation.tombstone_leaf())
    }

    /// Refuse a stage whose `payload` is not the entry the copy made: the
    /// rename into the trash entry would publish whatever took its place.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn judge_stage(&self) -> std::result::Result<(), RemovalFailure> {
        match payload_node(self.stage_dir, self.plan.is_folder()) {
            Ok(Some(found)) if found == self.sealed => Ok(()),
            _ => Err(self.failed(drifted(), RemovalContent::InPlace)),
        }
    }

    /// Rename the source to its hidden name and judge it there.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn take_hidden_name(&self) -> std::result::Result<(), RemovalFailure> {
        let removal = self.removal;
        if let Err(error) = no_replace::move_owned(
            removal.parent,
            Path::new(removal.leaf()),
            removal.parent,
            self.tombstone(),
        ) {
            return Err(self.failed(removal.refused(error), RemovalContent::InPlace));
        }
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&removal.hook_path, Step::Tombstoned);
        let at = self.tombstone().as_os_str();
        let node = self.plan.look.node();
        let judged = if self.plan.is_folder() {
            matches!(dir_at(removal.parent, at), Ok(Some(found)) if found == node)
        } else {
            matches!(file_at(removal.parent, at), Ok(Some(found)) if found.node() == node)
        };
        if !judged {
            let content = removal.back(
                removal.parent,
                self.tombstone(),
                RemovalContent::AtTombstone,
            );
            return Err(self.failed(drifted(), content));
        }
        Ok(())
    }

    /// Rename the stage's payload into the trash entry.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn place_payload(&self) -> std::result::Result<(), RemovalFailure> {
        let removal = self.removal;
        if let Err(error) = no_replace::move_owned(
            self.stage_dir,
            Path::new(PAYLOAD),
            removal.entry,
            Path::new(PAYLOAD),
        ) {
            let error = entry_error(&self.reservation.entry, error);
            let content = removal.back(
                removal.parent,
                self.tombstone(),
                RemovalContent::AtTombstone,
            );
            return Err(self.failed(error, content));
        }
        // The rename took whatever had the stage's name at that instant:
        // an entry put there since the stage was judged is not the copy,
        // and goes back before anything says it is.
        let placed = payload_node(removal.entry, self.plan.is_folder());
        if !matches!(placed, Ok(Some(found)) if found == self.sealed) {
            return Err(self.failed(drifted(), self.unplace()));
        }
        #[cfg(any(test, feature = "test-hooks"))]
        removal_hooks::run(&removal.hook_path, Step::PayloadPlaced);
        Ok(())
    }

    /// Take a publication back once its payload is in the entry: the
    /// payload into its stage, by a rename to a name only this removal owns,
    /// which passes under no private name, and then the hidden name to the
    /// source's name, or beside it. Answers where the content is.
    fn unplace(&self) -> RemovalContent {
        let removal = self.removal;
        match no_replace::move_owned(
            removal.entry,
            Path::new(PAYLOAD),
            self.stage_dir,
            Path::new(PAYLOAD),
        ) {
            Ok(()) => removal.back(
                removal.parent,
                self.tombstone(),
                RemovalContent::AtTombstone,
            ),
            Err(error) => {
                tracing::error!(
                    payload = %self.reservation.entry.join(PAYLOAD).display(),
                    %error,
                    "remove: a published copy could not leave its trash entry, kept for the replay"
                );
                RemovalContent::InTrashForReplay
            }
        }
    }

    /// Write the entry's `meta.json`, or take the publication back.
    #[allow(
        clippy::result_large_err,
        reason = "a refusal carries its error and where the content is, once per removal; \
                  Windows paths put it past the lint's bound"
    )]
    fn publish_meta(
        &self,
        manifest: &Manifest,
        deleted_at: i64,
    ) -> std::result::Result<(), RemovalFailure> {
        let entry = &self.reservation.entry;
        let Err(error) = trash::write_meta_at(
            entry,
            &self.plan.path,
            manifest.size,
            manifest.is_dir,
            deleted_at,
        ) else {
            return Ok(());
        };
        // A write that answers an error can have landed: a meta.json beside
        // no payload would read as a finished delete.
        if let Err(unlink) = trash::clear_meta(entry) {
            tracing::warn!(
                entry = %entry.display(),
                %unlink,
                "remove: the meta.json of a refused publication could not be unlinked",
            );
        }
        Err(self.failed(error, self.unplace()))
    }

    /// The refusal `error` with the content where `content` says, which
    /// [`Workspace::remove_staged`] answers once the handles are closed, the
    /// entry discarded unless the content is left to the replay. The stage is
    /// left either way, for the replay or, its entry holding no intent, the
    /// next reservation to reclaim, so a refusal walks no tree under the
    /// caller's lock.
    fn failed(&self, error: ChanError, content: RemovalContent) -> RemovalFailure {
        RemovalFailure { error, content }
    }
}

/// One copy of a removal's source into its stage, as it goes.
struct StageCopy<'a> {
    /// The source's workspace path.
    source: &'a str,
    /// The source folder or file, whose device a folder to copy must share.
    device: NodeId,
    entries: Vec<Tracked>,
    left_behind: Vec<String>,
    size: u64,
    cancelled: &'a dyn Fn() -> bool,
    /// The source's absolute path, which the test seams are keyed by.
    #[cfg(test)]
    abs: PathBuf,
}

/// A step of a folder copy's walk: a folder of the source to copy, by its
/// path below the source and its identity, or a copied folder whose
/// entries are all made, which waits for its mode and its sync.
enum Pending {
    Visit { below: String, node: NodeId },
    Finish { below: String, mode: Option<u32> },
}

/// The folders of a source a copy opened, each from the one above it by
/// the identity it recorded, at most [`FOLDERS_HELD`] open at a time
/// besides the source's own; a folder whose handle was closed is opened
/// again from the nearest one still open.
struct SourceFolders {
    source: Dir,
    nodes: HashMap<String, NodeId>,
    open: HashMap<String, Dir>,
}

impl SourceFolders {
    fn new(source: Dir) -> Self {
        Self {
            source,
            nodes: HashMap::new(),
            open: HashMap::new(),
        }
    }

    /// The folder at `path`, the one the copy recorded there: `Ok(None)`
    /// when another entry, or none, is at its name or a name above it.
    fn open(&mut self, path: &str) -> std::io::Result<Option<&Dir>> {
        if path.is_empty() {
            return Ok(Some(&self.source));
        }
        if !self.open.contains_key(path) {
            let mut chain = vec![path];
            let mut up = split(path).0;
            while !up.is_empty() && !self.open.contains_key(up) {
                chain.push(up);
                up = split(up).0;
            }
            let mut dir = match self.open.get(up) {
                Some(dir) => dir.try_clone()?,
                None => self.source.try_clone()?,
            };
            for step in chain.into_iter().rev() {
                let Some(node) = self.nodes.get(step) else {
                    return Ok(None);
                };
                match pass_dir_at(&dir, OsStr::new(split(step).1), *node)? {
                    Some(next) => dir = next,
                    None => return Ok(None),
                }
            }
            if self.open.len() >= FOLDERS_HELD {
                self.open.clear();
            }
            self.open.insert(path.to_owned(), dir);
        }
        Ok(self.open.get(path))
    }
}

impl StageCopy<'_> {
    fn cancel_point(&self) -> Result<()> {
        if (self.cancelled)() {
            return Err(ChanError::Cancelled);
        }
        Ok(())
    }

    /// Name the entry at `below` in [`StagedRemoval::left_behind`].
    fn leave(&mut self, below: &str) {
        let path = if below.is_empty() {
            self.source.to_owned()
        } else {
            format!("{}/{below}", self.source)
        };
        self.left_behind.push(path);
    }

    /// Copy the source folder `source`, listed as `names` and recorded as
    /// `node`, into `payload`, one folder at a time from a list of the
    /// folders still to copy: each made before what it holds, and finished
    /// (its mode set, then synced) after all of it.
    fn tree(
        &mut self,
        source: Dir,
        names: Vec<OsString>,
        payload: &Path,
        node: NodeId,
    ) -> Result<()> {
        let mut folders = SourceFolders::new(source);
        let mut pending = Vec::new();
        let inner = self.folder(&folders.source, "", names, node, payload, &mut pending)?;
        queue(&mut folders, &mut pending, inner);
        while let Some(step) = pending.pop() {
            match step {
                Pending::Finish { below: at, mode } => finish_folder(&below(payload, &at), mode)?,
                Pending::Visit { below: at, node } => {
                    self.cancel_point()?;
                    let opened = match folders.open(&at) {
                        Ok(Some(dir)) => list_names(dir).ok().map(|names| (dir, names)),
                        _ => None,
                    };
                    let Some((src, names)) = opened else {
                        self.leave(&at);
                        continue;
                    };
                    let inner = self.folder(src, &at, names, node, payload, &mut pending)?;
                    queue(&mut folders, &mut pending, inner);
                }
            }
        }
        Ok(())
    }

    /// Copy the folder `src`, at `at` below the source and listed as
    /// `names`: make it, put its finish on `pending`, copy its files and
    /// symlinks, and answer the folders it holds that are to be copied.
    fn folder(
        &mut self,
        src: &Dir,
        at: &str,
        names: Vec<OsString>,
        node: NodeId,
        payload: &Path,
        pending: &mut Vec<Pending>,
    ) -> Result<Vec<(String, NodeId)>> {
        self.cancel_point()?;
        let dst = below(payload, at);
        std::fs::create_dir(&dst).map_err(|error| stage_error(&dst, error))?;
        let copy = open_entry(&dst)
            .and_then(|made| dir_node(&made))
            .map_err(|error| stage_error(&dst, error))?;
        self.entries
            .push(Tracked::new(at, Kind::Folder { node, copy }));
        pending.push(Pending::Finish {
            below: at.to_owned(),
            mode: folder_mode(src),
        });
        let mut inner = Vec::new();
        for name in names {
            self.cancel_point()?;
            let Some(text) = name.to_str() else {
                self.leave(&join(at, &name.to_string_lossy()));
                continue;
            };
            let child = join(at, text);
            let target = dst.join(&name);
            let file_type = match src.symlink_metadata(&name) {
                Ok(meta) => meta.file_type(),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(_) => {
                    self.leave(&child);
                    continue;
                }
            };
            if file_type.is_dir() {
                // Opened from `src` by this identity when its turn comes,
                // unless it is on another device than the source.
                match dir_at(src, &name) {
                    Ok(Some(node)) if node.same_device(&self.device) => inner.push((child, node)),
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    _ => self.leave(&child),
                }
            } else if file_type.is_file() {
                self.child_file(src, &name, &child, &target)?;
            } else if file_type.is_symlink() {
                self.symlink(src, &name, &child, &target)?;
            } else {
                self.leave(&child);
            }
        }
        Ok(inner)
    }

    /// Copy the regular file `name` of `src`, unless it cannot be opened, or
    /// is no longer a regular file once it is, which leaves it out.
    fn child_file(&mut self, src: &Dir, name: &OsStr, child: &str, target: &Path) -> Result<()> {
        let opened = match open_to_read(src, name) {
            Ok(Some(file)) => file_of_handle(&file)
                .ok()
                .flatten()
                .map(|before| (file, before)),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            _ => None,
        };
        match opened {
            Some((file, before)) => self.file(file, before, child, target),
            None => {
                self.leave(child);
                Ok(())
            }
        }
    }

    /// Stream the open file `file`, at `below` under the source and with
    /// the marks `before` its handle had, into `target` with its SHA-256,
    /// give it the source's permission bits, sync it, read it back against
    /// that digest, and record it, drifted when its handle's marks moved
    /// before its last byte. At most the length `before` records is read:
    /// what a file gains meanwhile moves its marks, and is not copied.
    fn file(
        &mut self,
        mut file: std::fs::File,
        before: FileId,
        below: &str,
        target: &Path,
    ) -> Result<()> {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .map_err(|error| stage_error(target, error))?;
        #[cfg(test)]
        seams::run(&self.seam_key(below), seams::Point::Reading, target);
        let mut hasher = Sha256::new();
        let copied = copy_bounded(
            &mut file,
            before.len(),
            self.cancelled,
            |bytes| {
                hasher.update(bytes);
                out.write_all(bytes)
                    .map_err(|error| stage_error(target, error))
            },
            |error| ChanError::Io(format!("reading {}/{below}: {error}", self.source)),
        )?;
        let after = file_of_handle(&file).map_err(ChanError::from)?;
        set_mode_of(&out, &file).map_err(|error| stage_error(target, error))?;
        fs_ops::sync_file_observed(&out).map_err(|error| stage_error(target, error))?;
        drop(out);
        let sha256: [u8; 32] = hasher.finalize().into();
        #[cfg(test)]
        seams::run(&self.seam_key(below), seams::Point::Readback, target);
        read_back(target, &sha256, copied, self.cancelled)?;
        self.size = self.size.saturating_add(copied);
        self.entries.push(Tracked::new(
            below,
            Kind::File {
                stamp: before,
                sha256: Some(sha256),
                drifted: after != Some(before),
                copied,
            },
        ));
        Ok(())
    }

    /// Make the symlink `name` of `src` again at `target`, with the target
    /// it has, on Unix; elsewhere, or for a target that is not UTF-8, leave
    /// it out.
    fn symlink(&mut self, src: &Dir, name: &OsStr, child: &str, target: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            let link = match src.read_link_contents(name) {
                Ok(link) => link,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
                Err(_) => {
                    self.leave(child);
                    return Ok(());
                }
            };
            let Some(text) = link.to_str().map(str::to_owned) else {
                self.leave(child);
                return Ok(());
            };
            std::os::unix::fs::symlink(&link, target)
                .map_err(|error| stage_error(target, error))?;
            self.entries
                .push(Tracked::new(child, Kind::Symlink { target: text }));
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (src, name, target);
            self.leave(child);
            Ok(())
        }
    }

    #[cfg(test)]
    fn seam_key(&self, below: &str) -> PathBuf {
        if below.is_empty() {
            self.abs.clone()
        } else {
            self.abs.join(below)
        }
    }
}

/// Put the folders `inner` on `pending`, last name first, so the walk
/// copies them in name order, each opened by the identity recorded here.
fn queue(folders: &mut SourceFolders, pending: &mut Vec<Pending>, inner: Vec<(String, NodeId)>) {
    for (child, node) in inner.into_iter().rev() {
        folders.nodes.insert(child.clone(), node);
        pending.push(Pending::Visit { below: child, node });
    }
}

/// The permission bits of the folder `dir`, on Unix, where its look reads.
fn folder_mode(dir: &Dir) -> Option<u32> {
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt as _;
        dir.dir_metadata()
            .ok()
            .map(|meta| meta.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

/// Finish the copied folder `dst`: its source's permission bits `mode`,
/// on Unix, then its sync.
fn finish_folder(dst: &Path, mode: Option<u32>) -> Result<()> {
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(mode))
            .map_err(|error| stage_error(dst, error))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    sync_folder(dst)
}

/// Give the copy `out` the permission bits of the open source file
/// `source`, on Unix.
fn set_mode_of(out: &std::fs::File, source: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = source.metadata()?.permissions().mode() & 0o7777;
        out.set_permissions(std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (out, source);
        Ok(())
    }
}

/// Sync the folder at `path`, outside the workspace, through a handle of
/// its own, meeting the durability seam.
fn sync_folder(path: &Path) -> Result<()> {
    let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())
        .map_err(|error| ChanError::Io(format!("syncing {}: {error}", path.display())))?;
    fs_ops::sync_dir_observed(&dir)
}

/// The original of a published removal under its hidden name: the folder
/// that holds the name, the name, its workspace path, and the payload of
/// the trash entry it is checked against.
struct Tombstone<'a> {
    parent: &'a Dir,
    name: &'a str,
    leaf: &'a OsStr,
    /// The source's own last name, which what is left of it is named beside.
    source: OsString,
    rel: PathBuf,
    payload: PathBuf,
}

impl<'a> Tombstone<'a> {
    fn new(parent: &'a Dir, leaf: &'a str, entry: &Path, rel_path: &Path) -> Self {
        Self {
            parent,
            name: leaf,
            leaf: OsStr::new(leaf),
            source: rel_path.file_name().unwrap_or_default().to_os_string(),
            rel: rel_path.with_file_name(leaf),
            payload: entry.join(PAYLOAD),
        }
    }

    /// The copy of the entry at `path` below the source.
    fn payload_of(&self, path: &str) -> PathBuf {
        below(&self.payload, path)
    }

    /// The workspace path of the entry at `path` below the source.
    fn rel_of(&self, path: &str) -> PathBuf {
        below(&self.rel, path)
    }

    /// Where the entry at `path` below the source goes when its own name is
    /// taken on its way back from its private name: `None` for an entry of
    /// a folder, which takes the first free name beside its own, and the
    /// source's name for the source itself, a file removed alone. Its own
    /// name is the hidden one, and a name beside that would be hidden too
    /// and recorded nowhere, so it goes beside the source's name instead,
    /// where it is seen.
    fn beside(&self, path: &str) -> Option<&OsStr> {
        path.is_empty().then_some(self.source.as_os_str())
    }

    /// The private name the entry at `position` of the manifest takes in
    /// its own folder between its move aside and its unlink
    /// ([`aside_name`]).
    fn aside_of(&self, position: usize) -> OsString {
        aside_name(self.name, position).into()
    }

    /// Whether the payload holds, at `path` below the source, the folder
    /// `copy` the stage made there, looked at without following a link.
    fn holds_copy(&self, path: &str, copy: NodeId) -> bool {
        let at = self.payload_of(path);
        let (Some(folder), Some(leaf)) = (at.parent(), at.file_name()) else {
            return false;
        };
        open_entry(folder)
            .and_then(|folder| dir_at(&folder, leaf))
            .is_ok_and(|found| found == Some(copy))
    }
}

/// The private name the entry at `position` of a removal's manifest takes
/// in its own folder for the moment between its move aside and its unlink:
/// the removal's hidden name `tombstone`, `.aside-` and the position. It is
/// in the reserved namespace, as the hidden name is, no other removal makes
/// it, and the replay finds an entry a dead process left under it by the
/// manifest alone.
fn aside_name(tombstone: &str, position: usize) -> String {
    format!("{}{position}", aside_prefix(tombstone))
}

/// What begins every [`aside_name`] of the removal whose hidden name is
/// `tombstone`.
fn aside_prefix(tombstone: &str) -> String {
    format!("{tombstone}.aside-")
}

/// What begins the name of every temporary a copy again of the removal
/// whose hidden name is `tombstone` writes beside a copy, before the
/// entry's position in the manifest. The atomic writer's prefix is not
/// used: a source can hold files of that shape, which are copied and listed
/// like any other and must never read as a temporary of this removal.
fn recopy_prefix(tombstone: &str) -> String {
    format!("{tombstone}.recopy-")
}

/// A folder of the original, as one call found it.
enum Folder {
    /// The folder the copy recorded, opened.
    Open(Dir),
    /// Nothing at its name, or under a folder with nothing at its name.
    Missing,
    /// Another entry at its name, or under a folder that is not the one
    /// recorded, or a look that failed.
    Foreign,
}

/// Where an entry of the original is.
enum Place<'s> {
    At(&'s Dir, &'s OsStr),
    Missing,
    Foreign,
}

/// The folders of an original one call opened, by their paths below the
/// source, each from the one above it by the identity the copy recorded, at
/// most [`FOLDERS_HELD`] at a time.
struct Folders<'t> {
    tomb: &'t Tombstone<'t>,
    open: HashMap<String, Folder>,
}

impl<'t> Folders<'t> {
    fn new(tomb: &'t Tombstone<'t>) -> Self {
        Self {
            tomb,
            open: HashMap::new(),
        }
    }

    /// The folder at `path`, opened once per call.
    fn folder(&mut self, manifest: &Manifest, path: &str) -> &Folder {
        if !self.open.contains_key(path) {
            let found = match manifest.folder_node(path) {
                None => Folder::Foreign,
                Some(node) if path.is_empty() => {
                    open_folder(self.tomb.parent, self.tomb.leaf, node)
                }
                Some(node) => {
                    let (up, leaf) = split(path);
                    match self.folder(manifest, up) {
                        Folder::Open(dir) => open_folder(dir, OsStr::new(leaf), node),
                        Folder::Missing => Folder::Missing,
                        Folder::Foreign => Folder::Foreign,
                    }
                }
            };
            if self.open.len() >= FOLDERS_HELD {
                self.open.clear();
            }
            self.open.insert(path.to_owned(), found);
        }
        &self.open[path]
    }

    /// The folder handle and the name of the entry at `path`: the hidden
    /// name in the folder that holds it for the source itself.
    fn place<'s>(&'s mut self, manifest: &Manifest, path: &'s str) -> Place<'s> {
        if path.is_empty() {
            return Place::At(self.tomb.parent, self.tomb.leaf);
        }
        let (up, leaf) = split(path);
        match self.folder(manifest, up) {
            Folder::Open(dir) => Place::At(dir, OsStr::new(leaf)),
            Folder::Missing => Place::Missing,
            Folder::Foreign => Place::Foreign,
        }
    }

    /// Whether anything has the name of the entry at `path` now, looked at
    /// without following it.
    fn holds(&mut self, manifest: &Manifest, path: &str) -> bool {
        match self.place(manifest, path) {
            Place::At(folder, leaf) => folder.symlink_metadata(leaf).is_ok(),
            Place::Missing | Place::Foreign => false,
        }
    }

    /// Close the folder at `path` and every folder below it, so none is
    /// held open while it is removed (Windows refuses to remove a folder
    /// with an open handle).
    fn forget(&mut self, path: &str) {
        let under = format!("{path}/");
        self.open
            .retain(|key, _| !(path.is_empty() || key == path || key.starts_with(&under)));
    }

    /// The entries of the verified folder at `path` the manifest does not
    /// have; 0 where it cannot be listed. A name under which this removal
    /// takes an entry aside is not one: its entry's own check settles it.
    fn extra_in(&mut self, manifest: &Manifest, path: &str) -> usize {
        let aside = aside_prefix(self.tomb.name);
        let Folder::Open(dir) = self.folder(manifest, path) else {
            return 0;
        };
        let Ok(entries) = dir.entries() else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| match entry.file_name().to_str() {
                Some(name) => {
                    !manifest.index.contains_key(&join(path, name)) && !name.starts_with(&aside)
                }
                None => true,
            })
            .count()
    }
}

/// Open the folder `leaf` of `dir` as the folder `node`, following no link.
fn open_folder(dir: &Dir, leaf: &OsStr, node: NodeId) -> Folder {
    match pass_dir_at(dir, leaf, node) {
        Ok(Some(opened)) => Folder::Open(opened),
        Ok(None) => match dir.symlink_metadata(leaf) {
            Err(error) if error.kind() == ErrorKind::NotFound => Folder::Missing,
            _ => Folder::Foreign,
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Folder::Missing,
        Err(_) => Folder::Foreign,
    }
}

/// Check every entry of `manifest` against the original under `tomb` and
/// its copy ([`Workspace::verify_removal`]), `verifying` run once before the
/// first.
fn verify(
    tomb: &Tombstone<'_>,
    manifest: &mut Manifest,
    verifying: &dyn Fn(),
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    for tracked in &mut manifest.entries {
        tracked.verdict = Verdict::Unchecked;
        tracked.look = None;
        if tracked.attempt == Attempt::Kept {
            tracked.attempt = Attempt::Untried;
        }
    }
    manifest.cursor = 0;
    manifest.extra = 0;
    verifying();
    let mut folders = Folders::new(tomb);
    let checked = check_all(&mut folders, manifest, cancelled);
    // A cancel or an error keeps the verdicts given before it, and the
    // entries they verified are removable all the same.
    manifest.removable = manifest.count_pending();
    checked
}

/// The checks of [`verify`], entry by entry, each verdict set as it is
/// given.
fn check_all(
    folders: &mut Folders<'_>,
    manifest: &mut Manifest,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    for position in 0..manifest.entries.len() {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let tracked = &manifest.entries[position];
        let (verdict, look, extra, aside) = if tracked.attempt == Attempt::Removed {
            // This removal took the entry, and its copy is the only one
            // now. Whatever has the name is another program's: it is never
            // compared with the copy, so never copied over it, and it stays.
            let taken = folders.holds(manifest, &tracked.path);
            (Verdict::Gone, None, usize::from(taken), Aside::None)
        } else {
            let aside = look_aside(folders, manifest, position, cancelled)?;
            let (verdict, look) = check_entry(folders, manifest, position, cancelled)?;
            let listed =
                if verdict == Verdict::Verified && matches!(tracked.kind, Kind::Folder { .. }) {
                    folders.extra_in(manifest, &tracked.path)
                } else {
                    0
                };
            (verdict, look, listed, aside)
        };
        manifest.extra += extra;
        let tracked = &mut manifest.entries[position];
        tracked.verdict = verdict;
        tracked.look = look;
        tracked.aside = aside;
    }
    Ok(())
}

/// What the private name of the file or symlink at `position` holds
/// ([`aside_name`]), where a removal that stopped between its move aside and
/// its unlink left the entry. It is only read: a check writes nothing in
/// the original. A file is proven there as a check proves one, but without
/// its change time, which the move aside moved; a symlink by its target and
/// its copy's.
fn look_aside(
    folders: &mut Folders<'_>,
    manifest: &Manifest,
    position: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Aside> {
    let tracked = &manifest.entries[position];
    if matches!(tracked.kind, Kind::Folder { .. }) {
        return Ok(Aside::None);
    }
    let tomb = folders.tomb;
    let aside = tomb.aside_of(position);
    #[cfg(test)]
    let rel = tomb.rel_of(&tracked.path);
    let payload = tomb.payload_of(&tracked.path);
    let Place::At(folder, _) = folders.place(manifest, &tracked.path) else {
        return Ok(Aside::None);
    };
    if folder.symlink_metadata(&aside).is_err() {
        return Ok(Aside::None);
    }
    Ok(match &tracked.kind {
        Kind::File { .. } => match tracked.expected() {
            Expected::Compare { stamp, sha256, .. } => {
                let found = FileCheck {
                    tracked,
                    stamp,
                    sha256,
                    moved: true,
                    payload: &payload,
                    #[cfg(test)]
                    rel: &rel,
                }
                .run(folder, &aside, cancelled)?;
                match found {
                    Found::Same(look) => Aside::File(look),
                    _ => Aside::Other,
                }
            }
            Expected::Verdict(_) => Aside::Other,
        },
        Kind::Symlink { target } => match link_at(folder, &aside, target) {
            Some(link) if copy_points_to(&payload, target) => Aside::Link(link),
            _ => Aside::Other,
        },
        Kind::Folder { .. } => Aside::None,
    })
}

/// Settle the entry at `position`, which waits under its private name, by
/// what `left` says of it: one the last check proved there to be the entry
/// copied, and that is still what the check saw, is unlinked, as the removal
/// that left it was about to; anything else is given the entry's name back,
/// or the first free name beside it, where the next check judges it. One
/// namespace operation, made by a removal or a release, never by a check.
/// A move back that is refused leaves the entry under the private name
/// ([`Tried::Aside`]).
fn settle_aside(
    folders: &mut Folders<'_>,
    manifest: &Manifest,
    position: usize,
    left: Aside,
) -> Result<Tried> {
    let tracked = &manifest.entries[position];
    let tomb = folders.tomb;
    let aside = tomb.aside_of(position);
    let rel = tomb.rel_of(&tracked.path);
    let Place::At(folder, leaf) = folders.place(manifest, &tracked.path) else {
        return Ok(Tried::Kept);
    };
    let proven = match (left, &tracked.kind) {
        (Aside::File(look), Kind::File { .. }) => handle_look(folder, &aside) == Some(look),
        (Aside::Link(link), Kind::Symlink { target }) => {
            link_at(folder, &aside, target) == Some(link)
        }
        _ => false,
    };
    if proven {
        return match unlink(folder, &aside) {
            Ok(true) => Ok(Tried::Removed),
            Ok(false) => Ok(Tried::Kept),
            Err(error) => Err(fs_ops::map_cap_err(error, &rel)),
        };
    }
    match folder.symlink_metadata(&aside) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Tried::Kept),
        _ => {}
    }
    let beside = tomb.beside(&tracked.path);
    Ok(
        match put_back(folder, Path::new(&aside), leaf, beside, &rel) {
            Ok(()) => Tried::Kept,
            Err(error) => Tried::Aside(error),
        },
    )
}

/// Settle every entry known to be under its private name
/// ([`Workspace::release_leftovers`]): the ones the last check found there,
/// the ones a removal could not give their names back, and, for a file
/// removed alone, whatever a look finds under its private name beside the
/// hidden one, where a removal that never came back to say so left it. The
/// first settling refused is the answer.
fn settle_left(tomb: &Tombstone<'_>, manifest: &mut Manifest) -> Result<()> {
    if let Some(source) = manifest.entries.first_mut() {
        if source.aside == Aside::None
            && matches!(source.kind, Kind::File { .. })
            && tomb.parent.symlink_metadata(tomb.aside_of(0)).is_ok()
        {
            source.aside = Aside::Other;
        }
    }
    let mut folders = Folders::new(tomb);
    for position in 0..manifest.entries.len() {
        let left = manifest.entries[position].aside;
        if left == Aside::None {
            continue;
        }
        let settled = settle_aside(&mut folders, manifest, position, left)?;
        let tracked = &mut manifest.entries[position];
        match settled {
            Tried::Removed => {
                tracked.attempt = Attempt::Removed;
                tracked.aside = Aside::None;
            }
            Tried::Kept => tracked.aside = Aside::None,
            Tried::Aside(error) => return Err(error),
        }
    }
    Ok(())
}

/// The verdict of the entry at `position` of `manifest`, with a verified
/// file's marks as the check read them.
fn check_entry(
    folders: &mut Folders<'_>,
    manifest: &Manifest,
    position: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Verdict, Option<FileId>)> {
    let tracked = &manifest.entries[position];
    match &tracked.kind {
        Kind::Folder { copy, .. } => {
            let tomb = folders.tomb;
            Ok((
                match folders.folder(manifest, &tracked.path) {
                    // The original folder goes only where its copy is
                    // proven to be in the payload: a copy that lost the
                    // folder would otherwise restore without it.
                    Folder::Open(_) if tomb.holds_copy(&tracked.path, *copy) => Verdict::Verified,
                    Folder::Open(_) => Verdict::Uncertain,
                    Folder::Missing => Verdict::Gone,
                    Folder::Foreign => Verdict::Uncertain,
                },
                None,
            ))
        }
        Kind::File { .. } => check_file(folders, manifest, tracked, cancelled),
        Kind::Symlink { target } => Ok((check_symlink(folders, manifest, tracked, target), None)),
    }
}

/// The verdict of the file `tracked` ([`Workspace::verify_removal`]), with
/// its marks as its handle had them, before and after its hash, where it
/// is verified.
fn check_file(
    folders: &mut Folders<'_>,
    manifest: &Manifest,
    tracked: &Tracked,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Verdict, Option<FileId>)> {
    let (stamp, sha256, mismatch) = match tracked.expected() {
        Expected::Compare {
            stamp,
            sha256,
            mismatch,
        } => (stamp, sha256, mismatch),
        Expected::Verdict(verdict) => return Ok((verdict, None)),
    };
    let payload = folders.tomb.payload_of(&tracked.path);
    #[cfg(test)]
    let rel = folders.tomb.rel_of(&tracked.path);
    let (folder, leaf) = match folders.place(manifest, &tracked.path) {
        Place::At(folder, leaf) => (folder, leaf),
        Place::Missing => return Ok((Verdict::Gone, None)),
        Place::Foreign => return Ok((Verdict::Uncertain, None)),
    };
    let check = FileCheck {
        tracked,
        stamp,
        sha256,
        moved: false,
        payload: &payload,
        #[cfg(test)]
        rel: &rel,
    };
    Ok(match check.run(folder, leaf, cancelled)? {
        Found::Same(look) => (Verdict::Verified, Some(look)),
        Found::Changed => (mismatch, None),
        Found::Gone => (Verdict::Gone, None),
        Found::Other => (Verdict::Uncertain, None),
    })
}

/// What a [`FileCheck`] found at a name.
enum Found {
    /// The file the copy was made of, unwritten, its bytes and its copy's
    /// the bytes copied: its marks as its handle had them.
    Same(FileId),
    /// That file, written since, or a copy that no longer holds its bytes.
    Changed,
    /// Nothing.
    Gone,
    /// Another file, an entry that is not a regular file, or a name that
    /// cannot be looked at.
    Other,
}

/// One comparison of a file of the original with what was copied of it.
struct FileCheck<'a> {
    tracked: &'a Tracked,
    /// The marks and the digest the file and its copy must have.
    stamp: FileId,
    sha256: [u8; 32],
    /// Whether the file is looked at under the private name a removal took
    /// it to: the move moved its change time, which is then left out.
    moved: bool,
    payload: &'a Path,
    /// The entry's workspace path under the hidden name, which the test
    /// seam is keyed by.
    #[cfg(test)]
    rel: &'a Path,
}

impl FileCheck<'_> {
    fn unwritten(&self, found: &FileId) -> bool {
        if self.moved {
            self.stamp.same_file_unwritten(found)
        } else {
            self.tracked.unwritten(&self.stamp, found)
        }
    }

    /// Compare the file at `leaf` of `folder`: a look at the name, then a
    /// handle opened there without following a link, whose marks before
    /// its hash and after it must be the marks recorded, and both digests.
    /// The handle, not the name, decides which file is compared: one that
    /// is not the file the stage copied is [`Found::Other`], whatever the
    /// look saw.
    fn run(&self, folder: &Dir, leaf: &OsStr, cancelled: &dyn Fn() -> bool) -> Result<Found> {
        let staged = self.tracked.staged_node();
        match file_at(folder, leaf) {
            Ok(Some(looked)) if Some(looked.node()) != staged => return Ok(Found::Other),
            Ok(Some(looked)) if self.unwritten(&looked) => {}
            Ok(Some(_)) => return Ok(Found::Changed),
            Ok(None) => return Ok(Found::Other),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Found::Gone),
            Err(_) => return Ok(Found::Other),
        }
        #[cfg(test)]
        seams::run(self.rel, seams::Point::Looked, self.rel);
        let mut original = match open_to_read(folder, leaf) {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(Found::Other),
            Err(_) => return Ok(Found::Changed),
        };
        let before = match file_of_handle(&original) {
            Ok(Some(before)) if Some(before.node()) != staged => return Ok(Found::Other),
            Ok(Some(before)) if self.unwritten(&before) => before,
            Ok(Some(_)) => return Ok(Found::Changed),
            _ => return Ok(Found::Other),
        };
        let hashing = SystemTime::now();
        if !hashing
            .checked_sub(RACY_STAMP)
            .is_some_and(|settled| before.modified_before(settled))
        {
            return Ok(Found::Changed);
        }
        let len = self.stamp.len();
        let hashed = hash_file(&mut original, len, cancelled)?;
        #[cfg(test)]
        seams::run(self.rel, seams::Point::Hashed, self.rel);
        let after = file_of_handle(&original).ok().flatten();
        drop(original);
        let copy = match std::fs::File::open(self.payload) {
            Ok(mut file) => hash_file(&mut file, len, cancelled)?,
            Err(_) => None,
        };
        let same =
            after == Some(before) && hashed == Some(self.sha256) && copy == Some(self.sha256);
        Ok(if same {
            Found::Same(before)
        } else {
            Found::Changed
        })
    }
}

fn check_symlink(
    folders: &mut Folders<'_>,
    manifest: &Manifest,
    tracked: &Tracked,
    target: &str,
) -> Verdict {
    let payload = folders.tomb.payload_of(&tracked.path);
    let (folder, leaf) = match folders.place(manifest, &tracked.path) {
        Place::At(folder, leaf) => (folder, leaf),
        Place::Missing => return Verdict::Gone,
        Place::Foreign => return Verdict::Uncertain,
    };
    match folder.symlink_metadata(leaf) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Verdict::Gone,
        Ok(meta) if meta.file_type().is_symlink() => {}
        _ => return Verdict::Uncertain,
    }
    if link_at(folder, leaf, target).is_some() && copy_points_to(&payload, target) {
        Verdict::Verified
    } else {
        Verdict::Uncertain
    }
}

/// The symlink at `leaf` of `folder`, by identity, while it points exactly
/// where `target` says: `None` for any other entry, another target, or a
/// name that cannot be read. The two are compared as the strings they are,
/// never as paths: `x` and `x/` are equal paths, and only the first names a
/// regular file.
#[cfg(unix)]
fn link_at(folder: &Dir, leaf: &OsStr, target: &str) -> Option<NodeId> {
    let meta = folder.symlink_metadata(leaf).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let points_to = folder.read_link_contents(leaf).ok()?;
    (points_to.as_os_str() == OsStr::new(target)).then(|| NodeId::from_metadata(&meta))
}

/// Off Unix no stage copies a symlink, so none is ever proven.
#[cfg(not(unix))]
fn link_at(_folder: &Dir, _leaf: &OsStr, _target: &str) -> Option<NodeId> {
    None
}

/// Whether the copy at `payload` is a symlink that points exactly where
/// `target` says, compared as [`link_at`] compares.
fn copy_points_to(payload: &Path, target: &str) -> bool {
    std::fs::read_link(payload).is_ok_and(|points_to| points_to.as_os_str() == OsStr::new(target))
}

/// Copy each drifted file of `manifest` again ([`Workspace::recopy_drifted`]),
/// `recopying` run for each once its marks are read.
fn recopy(
    tomb: &Tombstone<'_>,
    manifest: &mut Manifest,
    recopying: &dyn Fn(),
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut folders = Folders::new(tomb);
    let copied = recopy_all(&mut folders, manifest, recopying, cancelled);
    // A file verified here can sit before the place the batches reached,
    // and a cancel or an error keeps what was verified before it.
    let removable = manifest.count_pending();
    if removable > manifest.removable {
        manifest.cursor = 0;
    }
    manifest.removable = removable;
    copied
}

/// The copies of [`recopy`], file by file, each verdict set as it is given.
fn recopy_all(
    folders: &mut Folders<'_>,
    manifest: &mut Manifest,
    recopying: &dyn Fn(),
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    for position in 0..manifest.entries.len() {
        if !manifest.entries[position].recopies() {
            continue;
        }
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let copied = recopy_file(folders, manifest, position, recopying, cancelled);
        let tracked = &mut manifest.entries[position];
        match copied {
            Ok(Some(Recopied { stamp, sha256, len })) => {
                tracked.recopy = Recopy::Done { stamp, sha256, len };
            }
            Ok(None) => {
                tracked.recopy = Recopy::Spent;
                tracked.verdict = Verdict::Uncertain;
                tracked.look = None;
                continue;
            }
            // A cancel put nothing in the copy's place: the file is drifted
            // still, and the next call copies it.
            Err(ChanError::Cancelled) => return Err(ChanError::Cancelled),
            Err(error) => {
                tracked.recopy = Recopy::Spent;
                tracked.verdict = Verdict::Uncertain;
                return Err(error);
            }
        }
        // The copy took its place, so the file is checked against it. A
        // cancel here says nothing of the file: it waits, unchecked, for
        // the next check.
        tracked.verdict = Verdict::Unchecked;
        tracked.look = None;
        let (verdict, look) = match check_entry(folders, manifest, position, cancelled) {
            Ok(checked) => checked,
            Err(ChanError::Cancelled) => return Err(ChanError::Cancelled),
            Err(_) => (Verdict::Uncertain, None),
        };
        let tracked = &mut manifest.entries[position];
        tracked.verdict = verdict;
        tracked.look = look;
    }
    Ok(())
}

/// What one copy again of a file put in place of its copy.
struct Recopied {
    /// The file's marks before its first byte was read, and after its last.
    stamp: FileId,
    /// The SHA-256 of the bytes copied.
    sha256: [u8; 32],
    /// How many bytes were copied.
    len: u64,
}

/// Copy the file at `position` of `manifest` from the original over its
/// copy ([`Recopied`]): `None`, with the copy left as it was, where the file
/// cannot be opened as a regular file, where the handle opened at its name
/// is not the file the stage copied, or where its marks moved while it was
/// read, since a read torn by a write is no better a copy than the first.
/// The handle's identity is what decides: another file at the name, put
/// there since the check or before it, is not this entry's, and its bytes
/// over the copy would leave the entry holding nothing of the file it was
/// made of.
fn recopy_file(
    folders: &mut Folders<'_>,
    manifest: &Manifest,
    position: usize,
    recopying: &dyn Fn(),
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<Recopied>> {
    let tracked = &manifest.entries[position];
    let payload = folders.tomb.payload_of(&tracked.path);
    let name = format!("{}{position}", recopy_prefix(folders.tomb.name));
    let Place::At(folder, leaf) = folders.place(manifest, &tracked.path) else {
        return Ok(None);
    };
    let Ok(Some(mut file)) = open_to_read(folder, leaf) else {
        return Ok(None);
    };
    let Ok(Some(before)) = file_of_handle(&file) else {
        return Ok(None);
    };
    if Some(before.node()) != tracked.staged_node() {
        return Ok(None);
    }
    recopying();
    let temp = RecopyTemp::write(&mut file, before.len(), &payload, &name, cancelled)?;
    if file_of_handle(&file).ok().flatten() != Some(before) {
        return Ok(None);
    }
    let (sha256, len) = (temp.sha256, temp.len);
    temp.persist(&payload)?;
    Ok(Some(Recopied {
        stamp: before,
        sha256,
        len,
    }))
}

/// A copy again written beside the copy it is to replace, under a name of
/// its removal's own ([`recopy_prefix`]), so the replay at open can tell one
/// a crash left from anything the payload holds; removed when dropped
/// unless it took the copy's name.
struct RecopyTemp {
    path: PathBuf,
    sha256: [u8; 32],
    len: u64,
    placed: bool,
}

impl RecopyTemp {
    /// Stream at most `len` bytes of `source` into the temporary `name`
    /// beside `copy`, made by an exclusive create, with their SHA-256, give
    /// it the source's permission bits, sync it and read it back whole
    /// against that digest.
    fn write(
        source: &mut std::fs::File,
        len: u64,
        copy: &Path,
        name: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let folder = copy
            .parent()
            .ok_or_else(|| ChanError::Io(format!("{} has no folder", copy.display())))?;
        let path = folder.join(name);
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| entry_error(folder, error))?;
        let mut temp = Self {
            path,
            sha256: [0; 32],
            len: 0,
            placed: false,
        };
        let mut hasher = Sha256::new();
        temp.len = copy_bounded(
            source,
            len,
            cancelled,
            |bytes| {
                hasher.update(bytes);
                out.write_all(bytes)
                    .map_err(|error| entry_error(copy, error))
            },
            |error| ChanError::Io(format!("copying again: {error}")),
        )?;
        set_mode_of(&out, source).map_err(|error| entry_error(copy, error))?;
        fs_ops::sync_file_observed(&out).map_err(|error| entry_error(copy, error))?;
        drop(out);
        temp.sha256 = hasher.finalize().into();
        read_back(&temp.path, &temp.sha256, temp.len, cancelled)?;
        Ok(temp)
    }

    /// Rename the temporary over `copy` and sync their folder.
    fn persist(mut self, copy: &Path) -> Result<()> {
        std::fs::rename(&self.path, copy).map_err(|error| entry_error(copy, error))?;
        self.placed = true;
        sync_folder(copy.parent().unwrap_or(copy))
    }
}

impl Drop for RecopyTemp {
    fn drop(&mut self) {
        if !self.placed {
            if let Err(error) = std::fs::remove_file(&self.path) {
                tracing::warn!(
                    temp = %self.path.display(),
                    %error,
                    "remove: a copy again's temporary is left for the replay",
                );
            }
        }
    }
}

/// What a removal did with the entry it tried.
enum Tried {
    /// It is gone from the original.
    Removed,
    /// It is left, at its name or beside it: not what was verified, a folder
    /// that holds something, or an entry given its name back.
    Kept,
    /// It is left under its private name: the move back was refused, with
    /// this error.
    Aside(ChanError),
}

/// Remove verified entries of the original and settle the ones left under
/// their private names, spending at most `batch` namespace operations and
/// always trying one entry ([`Workspace::remove_verified`]), answering how
/// many went.
fn remove_batch(tomb: &Tombstone<'_>, manifest: &mut Manifest, batch: usize) -> Result<usize> {
    let mut folders = Folders::new(tomb);
    let (mut spent, mut removed) = (0usize, 0);
    while manifest.cursor < manifest.order.len() {
        let position = manifest.order[manifest.cursor];
        let tracked = &manifest.entries[position];
        if !tracked.pending() {
            manifest.cursor += 1;
            continue;
        }
        // An entry under its private name is settled, by its unlink or its
        // move back, and is not tried for more before the next check.
        let settles = tracked.settles();
        let cost = if settles { 1 } else { tracked.removal_cost() };
        if spent > 0 && spent.saturating_add(cost) > batch {
            break;
        }
        manifest.cursor += 1;
        spent = spent.saturating_add(cost);
        manifest.removable = manifest.removable.saturating_sub(1);
        let outcome = if settles {
            settle_aside(&mut folders, manifest, position, tracked.aside)
        } else {
            remove_entry(&mut folders, manifest, position)
        };
        let tracked = &mut manifest.entries[position];
        match outcome {
            Ok(Tried::Removed) => {
                removed += 1;
                tracked.attempt = Attempt::Removed;
                tracked.aside = Aside::None;
            }
            Ok(Tried::Kept) => {
                tracked.attempt = Attempt::Kept;
                if settles {
                    tracked.aside = Aside::None;
                }
            }
            // The entry is recorded as left there, so the release settles
            // it though no check comes between.
            Ok(Tried::Aside(error)) => {
                tracked.attempt = Attempt::Kept;
                tracked.aside = Aside::Other;
                return Err(error);
            }
            Err(error) => {
                tracked.attempt = Attempt::Kept;
                return Err(error);
            }
        }
    }
    Ok(removed)
}

/// Remove the entry at `position` of `manifest` while it is still what was
/// verified: kept where it is not, or a folder is not empty.
fn remove_entry(folders: &mut Folders<'_>, manifest: &Manifest, position: usize) -> Result<Tried> {
    let tracked = &manifest.entries[position];
    let tomb = folders.tomb;
    let rel = tomb.rel_of(&tracked.path);
    let mapped = |error| fs_ops::map_cap_err(error, &rel);
    match &tracked.kind {
        Kind::Folder { node, copy } => {
            folders.forget(&tracked.path);
            let Place::At(folder, leaf) = folders.place(manifest, &tracked.path) else {
                return Ok(Tried::Kept);
            };
            if !matches!(dir_at(folder, leaf), Ok(Some(found)) if found == *node) {
                return Ok(Tried::Kept);
            }
            if !tomb.holds_copy(&tracked.path, *copy) {
                return Ok(Tried::Kept);
            }
            match folder.remove_dir(leaf) {
                Ok(()) => Ok(Tried::Removed),
                // POSIX lets `rmdir` refuse a folder that holds an entry with
                // either `ENOTEMPTY` or `EEXIST`.
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound
                            | ErrorKind::DirectoryNotEmpty
                            | ErrorKind::AlreadyExists
                    ) =>
                {
                    Ok(Tried::Kept)
                }
                Err(error) => Err(mapped(error)),
            }
        }
        Kind::File { .. } => {
            let Some(look) = tracked.look else {
                return Ok(Tried::Kept);
            };
            let Place::At(folder, leaf) = folders.place(manifest, &tracked.path) else {
                return Ok(Tried::Kept);
            };
            if handle_look(folder, leaf) != Some(look) {
                return Ok(Tried::Kept);
            }
            #[cfg(test)]
            seams::run(&rel, seams::Point::Unlinking, &rel);
            let beside = tomb.beside(&tracked.path);
            let aside = tomb.aside_of(position);
            remove_aside(folder, leaf, &aside, beside, &rel, |aside| {
                handle_look(folder, aside).is_some_and(|found| look.same_file_unwritten(&found))
            })
        }
        Kind::Symlink { target } => {
            let Place::At(folder, leaf) = folders.place(manifest, &tracked.path) else {
                return Ok(Tried::Kept);
            };
            let Some(link) = link_at(folder, leaf, target) else {
                return Ok(Tried::Kept);
            };
            #[cfg(test)]
            seams::run(&rel, seams::Point::Unlinking, &rel);
            let beside = tomb.beside(&tracked.path);
            let aside = tomb.aside_of(position);
            remove_aside(folder, leaf, &aside, beside, &rel, |aside| {
                link_at(folder, aside, target) == Some(link)
            })
        }
    }
}

/// The marks of the regular file at `leaf` of `folder`, read from a handle
/// opened there without following a link: `None` for anything else, or a
/// file that cannot be opened.
fn handle_look(folder: &Dir, leaf: &OsStr) -> Option<FileId> {
    let file = open_to_read(folder, leaf).ok().flatten()?;
    file_of_handle(&file).ok().flatten()
}

/// Remove the verified file or symlink at `leaf` of `folder`, at the
/// workspace path `rel`, which was what its check verified an instant ago:
/// take it to the private name `aside` in its folder, by a rename that
/// refuses an existing name and takes it to no other name on the way, and
/// unlink it there only while `is_verified`, asked of the private name,
/// says it is still that entry; another, put at the name in between, goes
/// back to it, or beside it, and is left. A process that dies between the
/// move and the unlink leaves the entry under `aside`, which the next check
/// finds and the next removal settles ([`settle_aside`]). It is kept where
/// nothing is at the name, or `aside` is taken by what an earlier removal
/// left there; and it is left under `aside` where it is not the entry
/// verified and its move back is refused, or where it is and its unlink is
/// ([`Tried::Aside`]), so that whoever comes next knows to settle it.
fn remove_aside(
    folder: &Dir,
    leaf: &OsStr,
    aside: &OsStr,
    beside: Option<&OsStr>,
    rel: &Path,
    is_verified: impl FnOnce(&OsStr) -> bool,
) -> Result<Tried> {
    match no_replace::move_owned(folder, Path::new(leaf), folder, Path::new(aside)) {
        Ok(()) => {}
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::AlreadyExists) => {
            return Ok(Tried::Kept)
        }
        Err(error) => return Err(fs_ops::map_cap_err(error, rel)),
    }
    #[cfg(test)]
    seams::run(rel, seams::Point::Aside, rel);
    if !is_verified(aside) {
        return Ok(
            match put_back(folder, Path::new(aside), leaf, beside, rel) {
                Ok(()) => Tried::Kept,
                Err(error) => Tried::Aside(error),
            },
        );
    }
    match unlink(folder, aside) {
        Ok(true) => Ok(Tried::Removed),
        Ok(false) => Ok(Tried::Kept),
        // The entry is under its private name and stays there.
        Err(error) => Ok(Tried::Aside(fs_ops::map_cap_err(error, rel))),
    }
}

/// Give the entry a removal took to the private name `aside` in `folder` the
/// name `leaf` back, or the first free name beside it; one that keeps the
/// private name is the answer. With `beside`, `leaf` is a name only the
/// removal owns, the hidden name of a file removed alone: it is taken by a
/// rename to an owned name, and where another entry has it, the entry goes
/// to the first free name beside `beside`, the source's own, never to one
/// beside the hidden name.
fn put_back(
    folder: &Dir,
    aside: &Path,
    leaf: &OsStr,
    beside: Option<&OsStr>,
    rel: &Path,
) -> Result<()> {
    let moved = match beside {
        None => move_to_free_name(folder, aside, folder, leaf).map(drop),
        Some(source) => match no_replace::move_owned(folder, aside, folder, Path::new(leaf)) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                move_to_free_sibling(folder, aside, folder, source).map(drop)
            }
            moved => moved,
        },
    };
    moved.map_err(|error| {
        tracing::error!(
            path = %rel.display(),
            aside = %aside.display(),
            %error,
            "remove: an entry taken aside for its removal could not be given its name back"
        );
        ChanError::Io(format!(
            "{} is left under the private name {}: {error}",
            rel.display(),
            aside.display()
        ))
    })
}

/// Unlink `leaf` of `folder`: `Ok(false)` when nothing is there.
fn unlink(folder: &Dir, leaf: &OsStr) -> std::io::Result<bool> {
    match folder.remove_file(leaf) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The replay at open of a cross-device delete whose copy is in its entry
/// `entry_dir`, for its original under the hidden name `tombstone` beside
/// the source at `rel_path`. Temporaries a copy again left beside the
/// copies, where a crash stopped it, are removed first: regular files named
/// as this removal names them ([`recopy_prefix`]) that its `staged.json`
/// does not list, and nothing else. Where the entry's `staged.json` reads,
/// the original is checked against it and the copy as
/// [`Workspace::verify_removal`] checks it, by the identities and both
/// SHA-256 digests, with no file copied again, and every verified entry is
/// removed, deepest first, a file or a symlink a removal left under its
/// private name settled in its turn (unlinked where the check proved it
/// the entry copied, anything else given its name back),
/// as [`Workspace::remove_verified`] removes one (a removal refused for
/// another reason is logged and ends the removal); where it does not read,
/// nothing is removed, and a file removed alone that was left under its
/// private name takes a free name beside the source's. Then what remains
/// under the hidden name takes the first free name beside the source's,
/// never the source's own. Nothing under the hidden name is `Ok`. So is a
/// source's folder that is gone, or no longer a folder: the copy, complete
/// as staged, is restorable, and the hidden name's last path is logged,
/// wherever that folder went with the original under it; a folder that is
/// there but holds no hidden name, another folder put at the name, is the
/// same. An error (the root, the source's folder that cannot be opened for
/// another reason, a look or the rename refused) leaves what remains where
/// it is.
pub(crate) fn replay_staged(
    root: &RootedFs,
    rel_path: &Path,
    tombstone: &Path,
    entry_dir: &Path,
) -> Result<()> {
    let hidden = tombstone.to_string_lossy();
    let manifest = Manifest::read(entry_dir);
    remove_recopy_temps(entry_dir, &hidden, manifest.as_ref());
    root.ensure_root_available()?;
    let (parent, leaf) = match root.removal_parent(rel_path) {
        Ok(found) => found,
        Err(error) if folder_gone(root, rel_path) => {
            tracing::warn!(
                hidden = %rel_path.with_file_name(tombstone).display(),
                %error,
                "trash: the folder of a cross-device delete's original is gone; \
                 its copy is restorable, and what the original held stays under \
                 the hidden name wherever that folder went",
            );
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    match manifest {
        // The check runs with nothing under the hidden name too: a file
        // removed alone waits beside it, under its private name, when the
        // process died between its move aside and its unlink.
        Some(mut manifest) => {
            let tomb = Tombstone::new(&parent, &hidden, entry_dir, rel_path);
            verify(&tomb, &mut manifest, &|| {}, &|| false)?;
            if let Err(error) = remove_batch(&tomb, &mut manifest, usize::MAX) {
                // An entry still under its private name would stay hidden
                // inside what is made visible, with nothing left to name
                // it once the intent goes: the next open tries again.
                if manifest
                    .entries
                    .iter()
                    .any(|tracked| tracked.aside != Aside::None)
                {
                    return Err(error);
                }
                tracing::warn!(
                    entry = %entry_dir.display(),
                    %error,
                    "trash: a checked original could not be removed whole; the rest stays visible",
                );
            }
        }
        // Nothing says what the private name of the source itself would
        // hold, so whatever has it becomes visible, as the rest does.
        None => {
            let aside = aside_name(&hidden, 0);
            if holds_entry(&parent, Path::new(&aside))? {
                move_to_free_sibling(&parent, Path::new(&aside), &parent, leaf)
                    .map(drop)
                    .map_err(|error| ChanError::Io(error.to_string()))?;
            }
        }
    }
    if !holds_entry(&parent, tombstone)? {
        return Ok(());
    }
    move_to_free_sibling(&parent, tombstone, &parent, leaf)
        .map(drop)
        .map_err(|error| ChanError::Io(error.to_string()))
}

/// Whether the folder that holds the source at `rel_path` is missing, or is
/// not a folder, under `root`.
fn folder_gone(root: &RootedFs, rel_path: &Path) -> bool {
    let Some(folder) = rel_path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    else {
        return false;
    };
    matches!(
        root.dir().open_dir(folder),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
    )
}

/// Remove the temporaries a copy again of the removal whose hidden name is
/// `tombstone` left in the entry `entry_dir`: the regular files named with
/// its prefix ([`recopy_prefix`]) beside the payload, and, where `manifest`
/// reads, in each copied folder of the payload, where a copy again writes
/// beside the copy it replaces. A name the manifest lists is a copy of a
/// file the source held, whatever its shape, and is never removed here. A
/// removal that fails is logged.
fn remove_recopy_temps(entry_dir: &Path, tombstone: &str, manifest: Option<&Manifest>) {
    let prefix = recopy_prefix(tombstone);
    let payload = entry_dir.join(PAYLOAD);
    // The entry's own level holds no copy but the payload itself.
    let mut levels = vec![(None, entry_dir.to_path_buf())];
    if let Some(manifest) = manifest {
        levels.extend(
            manifest
                .entries
                .iter()
                .filter_map(|tracked| match tracked.kind {
                    Kind::Folder { .. } => {
                        Some((Some(tracked.path.as_str()), below(&payload, &tracked.path)))
                    }
                    _ => None,
                }),
        );
    }
    for (folder, level) in levels {
        let Ok(children) = std::fs::read_dir(&level) else {
            continue;
        };
        for child in children.flatten() {
            let name = child.file_name();
            let Some(name) = name.to_str().filter(|name| name.starts_with(&prefix)) else {
                continue;
            };
            let listed = match (folder, manifest) {
                (Some(folder), Some(manifest)) => manifest.index.contains_key(&join(folder, name)),
                _ => false,
            };
            if listed || !child.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            if let Err(error) = std::fs::remove_file(child.path()) {
                tracing::warn!(
                    temp = %child.path().display(),
                    %error,
                    "trash: a copy again's temporary could not be removed",
                );
            }
        }
    }
}

/// Whether `name` in `parent` holds anything, looked at without following
/// it.
fn holds_entry(parent: &Dir, name: &Path) -> Result<bool> {
    match parent.symlink_metadata(name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ChanError::Io(error.to_string())),
    }
}

/// Remove the stage `stage`, best effort and logged; one already gone is
/// fine.
fn remove_stage(stage: &Path) {
    if let Err(error) = trash::remove_stage_tree(stage) {
        tracing::warn!(
            stage = %stage.display(),
            %error,
            "remove: a stage is left for the replay"
        );
    }
}

/// A failure in the stage, outside the workspace: always `Io`, never
/// `NotFound`, which a caller reads as the source missing.
fn stage_error(path: &Path, error: std::io::Error) -> ChanError {
    ChanError::Io(format!("trash staging {}: {error}", path.display()))
}

/// The names of `dir`, sorted.
fn list_names(dir: &Dir) -> std::io::Result<Vec<OsString>> {
    let mut names = dir
        .entries()?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// Read the staged file at `path` whole, through a handle of its own, and
/// compare its SHA-256 with `sha256`, taken of the `len` bytes as they were
/// copied: another digest, or another length, is an `Io` error. `cancelled`
/// is asked before each chunk (`Cancelled`).
fn read_back(path: &Path, sha256: &[u8; 32], len: u64, cancelled: &dyn Fn() -> bool) -> Result<()> {
    let mut file = std::fs::File::open(path).map_err(|error| stage_error(path, error))?;
    match hash_file(&mut file, len, cancelled)? {
        Some(read) if read == *sha256 => Ok(()),
        _ => Err(ChanError::Io(format!(
            "the copy at {} does not read back as the bytes copied",
            path.display()
        ))),
    }
}

/// The SHA-256 of `file`, which is to hold `len` bytes from where it is
/// read: `None` when a read fails, when it ends before `len` bytes, or when
/// it holds more, which is looked for by one read past them and never
/// hashed, so a file that grows without end ends the read all the same.
/// `cancelled` is asked before each chunk (`Cancelled`).
fn hash_file(
    file: &mut std::fs::File,
    len: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<[u8; 32]>> {
    let mut hasher = Sha256::new();
    let read = copy_bounded(
        file,
        len,
        cancelled,
        |bytes| {
            hasher.update(bytes);
            Ok(())
        },
        |error| ChanError::Io(error.to_string()),
    );
    let read = match read {
        Ok(read) => read,
        Err(ChanError::Cancelled) => return Err(ChanError::Cancelled),
        Err(_) => return Ok(None),
    };
    if read != len {
        return Ok(None);
    }
    let mut past = [0u8; 1];
    loop {
        match file.read(&mut past) {
            Ok(0) => return Ok(Some(hasher.finalize().into())),
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Ok(None),
        }
    }
}

/// Read at most `len` bytes of `file`, from where it is, giving each chunk
/// to `sink`, and answer how many were read: fewer than `len` where the
/// file ends first. `cancelled` is asked before each chunk (`Cancelled`); a
/// read that fails is the error `failed` makes of it.
fn copy_bounded(
    file: &mut std::fs::File,
    len: u64,
    cancelled: &dyn Fn() -> bool,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
    failed: impl FnOnce(std::io::Error) -> ChanError,
) -> Result<u64> {
    let mut chunk = vec![0u8; BINARY_STREAM_CHUNK_SIZE];
    let mut read = 0u64;
    while read < len {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let want = usize::try_from(len - read).map_or(chunk.len(), |left| left.min(chunk.len()));
        match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(count) => {
                sink(&chunk[..count])?;
                read += count as u64;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(failed(error)),
        }
    }
    Ok(read)
}

/// The entry a stage holds as its `payload`, by identity, looked at through
/// the stage's handle without following a link: a folder for the copy of a
/// folder, a regular file for the copy of a file. `Ok(None)` is an entry of
/// the other kind, or of neither.
fn payload_node(stage: &Dir, is_folder: bool) -> std::io::Result<Option<NodeId>> {
    let payload = OsStr::new(PAYLOAD);
    if is_folder {
        dir_at(stage, payload)
    } else {
        Ok(file_at(stage, payload)?.map(|file| file.node()))
    }
}

/// Open `leaf` of `parent` to read it, without following a final symlink
/// and without blocking on a special file (`O_NOFOLLOW | O_NONBLOCK`), so a
/// FIFO put at the name after it was looked at cannot hold the caller.
/// `Ok(None)` is a symlink at the name.
#[cfg(unix)]
fn open_to_read(parent: &Dir, leaf: &OsStr) -> std::io::Result<Option<std::fs::File>> {
    use rustix::fs::{openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match openat(parent, leaf, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(std::fs::File::from(fd))),
        Err(errno) if crate::file_identity::names_a_symlink(errno) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// Open `leaf` of `parent` to read it, a reparse point itself rather than
/// its target on Windows; the handle's identity then reads as no regular
/// file.
#[cfg(not(unix))]
fn open_to_read(parent: &Dir, leaf: &OsStr) -> std::io::Result<Option<std::fs::File>> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    parent
        .open_with(leaf, &options)
        .map(|file| Some(file.into_std()))
}

/// `path` below `base`, its components joined by `/`; `base` itself for
/// `""`.
fn below(base: &Path, path: &str) -> PathBuf {
    path.split('/')
        .filter(|name| !name.is_empty())
        .fold(base.to_path_buf(), |joined, name| joined.join(name))
}

/// The path `name` names in the folder at `path`, both below the source.
fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}/{name}")
    }
}

/// The folder and the last name of a path below the source.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// How many names deep a path below the source is; 0 for the source.
fn depth(path: &str) -> usize {
    if path.is_empty() {
        0
    } else {
        path.matches('/').count() + 1
    }
}

/// Whether every `/`-separated name of `path` is one plain name: no empty
/// name, no `.` or `..`, no separator or prefix of the platform's own.
fn plain_path(path: &str) -> bool {
    path.split('/').all(|name| {
        let mut components = Path::new(name).components();
        matches!(
            (components.next(), components.next()),
            (Some(std::path::Component::Normal(plain)), None) if plain == OsStr::new(name)
        )
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (position, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * position..2 * position + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Seams inside a cross-device removal where a test acts as another
/// program. In a staged copy: while a source file is read, after its
/// handle's marks are read and before its first byte is; and after its copy
/// is written and synced in the stage, before it is read back; each keyed
/// by the source file's absolute path and given the path of the copy in the
/// stage. In a check of a file of the original, after the look at its name
/// and before it is opened there, and after its bytes are hashed and before
/// its handle's marks are read again; and in the removal of a
/// file or a symlink, after the look at its name and before it is taken
/// aside, and again once it is under its private name, before it is judged
/// there; each keyed by and given its workspace path under the hidden name.
/// Each runs once, on the thread that reaches it. The guard removes a seam
/// nothing ran.
#[cfg(test)]
pub(super) mod seams {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Point {
        Reading,
        Readback,
        Looked,
        Hashed,
        Unlinking,
        Aside,
    }

    type Hook = Box<dyn FnOnce(&Path) + Send>;
    type Key = (PathBuf, Point);
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its seam if no copy ran it.
    pub(crate) struct Guard(Key);

    impl Drop for Guard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once, with the path of the copy in the stage, when the
    /// staged copy of the source file at `source` reaches `point`.
    pub(crate) fn at(
        source: &Path,
        point: Point,
        hook: impl FnOnce(&Path) + Send + 'static,
    ) -> Guard {
        let key = (source.to_path_buf(), point);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        Guard(key)
    }

    pub(super) fn run(source: &Path, point: Point, staged: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(source.to_path_buf(), point));
        if let Some(hook) = hook {
            hook(staged);
        }
    }
}

// The move facade of `Workspace`: a move of an entry of the user root that
// a crash at any point leaves recoverable, from the records it keeps in the
// workspace's editor store.

use std::sync::Arc;

use super::{FileStat, Workspace};
use crate::error::{ChanError, Result};
use crate::file_identity::{open_entry_at, EntryAt, FileJudgment, FileNumber, Opened};
use crate::fs_ops::{self, map_cap_err, WriteFailure};
use crate::move_intent::{Landed, MoveStore};
use crate::move_volume::{
    classify_walks, root_matches, stamp_proves, Classified, MoveArm, MoveClass, RawDomain,
    RootFields,
};
use crate::rooted_fs::{Observation, RootedFs, StagedWrite, Unobserved, Unproved, Way, WayEnd};

impl Workspace {
    /// The records of this workspace's moves, kept in its editor store
    /// ([`editor_sessions`](Self::editor_sessions)), which this opens on
    /// first use as that call does: its directory created, and every
    /// directory above it up to the chan home synced. Beyond that the call
    /// reads no file, writes none and makes no directory: a workspace that
    /// never moved anything keeps no move record and no directory for one.
    /// The value lives as long as the workspace, and every call answers the
    /// same one.
    pub fn move_store(&self) -> Result<&MoveStore> {
        if let Some(store) = self.move_store.get() {
            return Ok(store);
        }
        let records = Arc::clone(self.editor_store()?);
        Ok(self.move_store.get_or_init(|| MoveStore::open(records)))
    }
}

impl MoveClass {
    /// Decide how a move of the entry at `from` to the name `to`, both
    /// root-relative paths of `workspace`, is carried out.
    ///
    /// The call changes nothing: it walks from the root to the source and
    /// to the nearest folder that exists on the way to the destination, by
    /// each name's exact spelling and with no link followed, and asks the
    /// system where the root, each folder passed and the source itself
    /// live. It reads no file, lists no folder, and holds no handle when it
    /// returns. The destination's own name is not looked at.
    ///
    /// The answer is [`MoveArm::Stable`] only where every one of those reads
    /// lies in the root's domain on a filesystem whose entries a record can
    /// name across a restart. It is [`MoveArm::Fallback`] where that is not
    /// so and the move can still be made: also where a name on either way
    /// holds a link or anything but a folder, and where the source is a link
    /// or a special file, which are found before anything behind them is
    /// read. The class is of the tree as this call saw it; nothing holds the
    /// tree to it afterwards.
    ///
    /// Errors: a path that does not validate; a root that is gone or
    /// unreachable; a source that is absent, as `NotFound`; a source and a
    /// destination on two mounts for certain, as the `Io` error of a
    /// cross-device rename, where two subvolumes of one mount are not two
    /// mounts and stay the fallback's to move or refuse; and any walk, open
    /// or read the system refused, naming the step and the root-relative
    /// path it failed at. A refused read is never answered as a class.
    pub fn classify(workspace: &Workspace, from: &str, to: &str) -> Result<MoveClass> {
        let fs = &workspace.fs;
        let from_path = fs_ops::validate_rel(from)?;
        let to_path = fs_ops::validate_rel(to)?;
        let from = fs_ops::rel_path_text(&from_path);
        let to = fs_ops::rel_path_text(&to_path);
        let fallback = MoveClass {
            arm: MoveArm::Fallback,
        };
        let absent = || {
            let error = std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no entry to move at {from}"),
            );
            map_cap_err(error, &from_path)
        };

        fs.ensure_root_available()?;
        let root = fs.dir();
        let root_domain = domain_of(fs, "", &*root)?;

        let (from_dirs, from_leaf) = from.rsplit_once('/').unwrap_or(("", &from));
        let way = fs
            .pass_way(&root, from_dirs)
            .map_err(|error| map_cap_err(error, &from_path))?;
        if way.end == WayEnd::Short {
            return Err(absent());
        }
        let Some(mut from_domains) = passed_domains(fs, from_dirs, &way)? else {
            return Ok(fallback);
        };
        let folder = way.passed.last().map_or(&*root, |passed| &passed.dir);
        let opened = open_entry_at(folder, std::ffi::OsStr::new(from_leaf)).map_err(|error| {
            ChanError::io_with_context(error, format!("opening the source {from} for its volume"))
        })?;
        match opened {
            EntryAt::Absent => return Err(absent()),
            EntryAt::Other => return Ok(fallback),
            EntryAt::File(handle) | EntryAt::Directory(handle) => {
                from_domains.push(domain_of(fs, &from, &handle)?);
            }
        }
        drop(way);

        let to_dirs = to.rsplit_once('/').map_or("", |(dirs, _)| dirs);
        let way = fs
            .pass_way(&root, to_dirs)
            .map_err(|error| map_cap_err(error, &to_path))?;
        let Some(to_domains) = passed_domains(fs, to_dirs, &way)? else {
            return Ok(fallback);
        };
        drop(way);

        let arm = match classify_walks(&root_domain, &from_domains, &to_domains) {
            Classified::Stable => MoveArm::Stable,
            Classified::Fallback => MoveArm::Fallback,
            Classified::CrossDevice => {
                let error = std::io::Error::new(
                    std::io::ErrorKind::CrossesDevices,
                    format!("cannot move {from} to {to}: the two names are on different volumes"),
                );
                return Err(map_cap_err(error, &to_path));
            }
        };
        #[cfg(any(test, feature = "test-hooks"))]
        let arm = crate::move_hooks::forced_class(fs.root(), &from).unwrap_or(arm);
        Ok(MoveClass { arm })
    }
}

/// Where the entry at `rel` lives, read from `handle`
/// ([`RootedFs::domain_at`]), a failure naming what was being read.
fn domain_of(fs: &RootedFs, rel: &str, handle: &impl Opened) -> Result<RawDomain> {
    fs.domain_at(rel, handle).map_err(|error| {
        let entry = if rel.is_empty() {
            "the workspace root"
        } else {
            rel
        };
        ChanError::io_with_context(error, format!("reading the volume that holds {entry}"))
    })
}

/// Where each directory `way` passed on its walk of `dirs` lives, nearest
/// the root first. `None` is a walk that was blocked: a name on the way
/// holds a link or anything but a folder, and nothing is read of a way a
/// stable move could not take.
fn passed_domains(fs: &RootedFs, dirs: &str, way: &Way) -> Result<Option<Vec<RawDomain>>> {
    if way.end == WayEnd::Blocked {
        return Ok(None);
    }
    way.passed
        .iter()
        .map(|passed| domain_of(fs, &dirs[..passed.upto], &passed.dir))
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

impl Landed {
    /// Observe the regular file at `path`, a root-relative path of
    /// `workspace`: read it whole and prove which file it is.
    ///
    /// The observation walks from the workspace root to the file twice, by
    /// each name's exact spelling and with no link followed, once before the
    /// file is read and once after. On each walk every folder on the way,
    /// and then the file's own name, must be listed by its folder byte for
    /// byte, and must answer the same file number by its name and through
    /// the handle the walk holds. Every folder and the file itself must lie
    /// in the root's own volume, and the path the root is registered at
    /// must hold the directory that was opened, before the first walk and
    /// after the second. The file is read as [`Workspace::look`] reads one:
    /// whole, through one handle, within a look's bound, as text.
    ///
    /// The call changes nothing and syncs nothing. What it found is the
    /// value's to tell ([`Observed`]): the file as read, why the path
    /// vouches for no file, or why nothing could be observed. A path that
    /// does not validate is not observed. The value keeps the one handle
    /// the file was read through and no directory handle.
    pub fn observe(workspace: &Workspace, path: &str) -> Observed {
        let fs = &workspace.fs;
        let (rel, observation) = match fs_ops::validate_rel(path) {
            Ok(validated) => {
                let rel = fs_ops::rel_path_text(&validated);
                let observation = fs.observe_named(&rel);
                (rel, observation)
            }
            Err(error) => {
                let unobserved = Observation::Unobserved(Unobserved::Fault, error);
                (path.to_string(), unobserved)
            }
        };
        Observed { rel, observation }
    }
}

/// What one observation of a file's path found ([`Landed::observe`]): the
/// file as it was read, or why there is none to vouch for.
///
/// A value that read a file keeps the handle the file was read through for
/// as long as it lives, so the file's number is given to no other file
/// meanwhile. On Windows that handle may keep a folder above the file from
/// being renamed: drop the value before renaming one.
pub struct Observed {
    /// The path observed: root-relative as a validated path is spelled, or
    /// as it was given where it does not validate.
    rel: String,
    observation: Observation,
}

/// Whether a live file is the one a vouched image is of
/// ([`Observed::against`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// The observation read the very entry the image names, under the root
    /// the image was recorded under, with the image's length and bytes.
    Proved,
    /// The observation was made and does not prove the image, and why.
    Unproved(Unproved),
    /// No observation was made, and why. [`Unobserved::Changed`] is no
    /// observation where a first proof is wanted, and a difference where
    /// the file had been proved before: the caller knows which it asked.
    Unobserved(Unobserved),
}

impl Observed {
    /// Check that the path `workspace`'s root is registered at still holds
    /// the directory the workspace opened: the root still answers, and the
    /// path's file number, read now with no link followed at its last
    /// component, is the one read from the root's handle at its open.
    /// Another directory at the path, anything else there and nothing
    /// there are [`ChanError::WorkspaceRootMissing`]; a mount that does not
    /// answer is [`ChanError::RootUnavailable`]; a read that fails is an
    /// error too, never `Ok`. Nothing is changed.
    pub fn root_stands(workspace: &Workspace) -> Result<()> {
        workspace.fs.root_stands()
    }

    /// Whether the file this observation read is the one `vouched` is of.
    ///
    /// [`Proof::Proved`] asks all of: the root `vouched` was recorded under
    /// is the live root (its filesystem's name, the root directory's inode
    /// or file id, the volume's own identity, and its subvolume where the
    /// record holds one); the record
    /// put the file on its own root's device; the file read is on the live
    /// root's device or volume and has the recorded inode, or the recorded
    /// file id in all its 128 bits; and it holds the recorded length and
    /// bytes. No device number is compared across the record and the live
    /// tree, since a device number does not outlive a restart. The same
    /// entry with another length or other bytes is [`Unproved::Bytes`]; any
    /// other entry, and an image of another root, is
    /// [`Unproved::Identity`]. An observation that read no file answers
    /// what it found instead.
    pub fn against(&self, vouched: &Landed) -> Proof {
        let read = match &self.observation {
            Observation::Read(read) => read,
            Observation::Unproved(why) => return Proof::Unproved(*why),
            Observation::Unobserved(why, _) => return Proof::Unobserved(*why),
        };
        let root = &read.root;
        let rooted = vouched
            .root
            .as_ref()
            .is_some_and(|recorded| root_matches(recorded, &root.domain, &root.number));
        if !rooted || !stamp_proves(&vouched.stamp, vouched.rooted, &read.number, &root.number) {
            return Proof::Unproved(Unproved::Identity);
        }
        if read.stat.size != vouched.size() || read.sha256 != vouched.sha256() {
            return Proof::Unproved(Unproved::Bytes);
        }
        Proof::Proved
    }

    /// The judgment of the file this observation read, for a write that
    /// replaces it only while the path still names it: strict, so a rewrite
    /// in place, a rename and a link since the read all refuse the write,
    /// and held to the file's whole number at the write's last look, so
    /// another file at the name refuses it whatever its length, times and
    /// bytes. It keeps a clone of the handle the file was read through,
    /// made here. An observation that read no file has none to judge, and
    /// the error says what it found; a clone that fails is the error.
    pub fn judgment(&self) -> Result<FileJudgment> {
        let rel = &self.rel;
        match &self.observation {
            Observation::Read(read) => {
                let handle = read.file.try_clone().map_err(|error| {
                    let context = format!("cloning the handle {rel} was read through");
                    ChanError::io_with_context(error, context)
                })?;
                Ok(FileJudgment::of_read(handle.into_std(), read.id))
            }
            Observation::Unproved(why) => Err(ChanError::Io(format!(
                "no file to judge at {rel}: its observation found {}",
                found(*why)
            ))),
            Observation::Unobserved(_, error) => Err(ChanError::Io(format!(
                "no file to judge at {rel}: it was not observed: {error}"
            ))),
        }
    }

    /// The file number of the file this observation read, or `None` where
    /// it read none.
    pub fn number(&self) -> Option<FileNumber> {
        match &self.observation {
            Observation::Read(read) => Some(read.number),
            _ => None,
        }
    }

    /// The file this observation read as an image no record vouches for:
    /// its length, its digest, no version, and the entry and the root it
    /// was read as. A later observation proves that image as it proves a
    /// recorded one ([`against`](Self::against)). On a volume a move record
    /// cannot name, the image is of no root and nothing proves it. `None`
    /// where the observation read no file.
    pub fn evidence(&self) -> Option<Landed> {
        let Observation::Read(read) = &self.observation else {
            return None;
        };
        let root = &read.root;
        Some(Landed::read(
            read.stat.size,
            read.sha256,
            read.number.stamp(),
            read.number.device() == root.number.device(),
            RootFields::live(&root.domain, &root.number),
        ))
    }

    /// The bytes of the file this observation read, unchanged, or `None`
    /// where it read none.
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.observation {
            Observation::Read(read) => Some(&read.bytes),
            _ => None,
        }
    }
}

impl Landed {
    /// Replace the file `judgment` judged at `rel`, a root-relative path of
    /// `workspace`, with `text`, and answer which file the name holds
    /// after.
    ///
    /// The write is [`Workspace::write_text_judged_reported`]'s in every
    /// check, step, sync and failure: `text` is held to an editable-text
    /// name and the text budget, staged in a temporary beside the file,
    /// synced, and renamed over the file only while the root and the folder
    /// are the ones the path names and the path still names the judged
    /// file; the folder and every directory above it up to the root are
    /// synced after. A judgment of an observation
    /// ([`Observed::judgment`]) is strict and compares whole file numbers
    /// at that last look. A failure carries its error and whether the name
    /// may hold `text`, as that write's does.
    ///
    /// Beside that write, the temporary is pinned before its writable
    /// handle closes, by a second handle that reads and writes nothing and
    /// is held through the rename and its syncs. Then `rel` is walked once
    /// more from the root with no link followed and its name is opened
    /// once, and the pin is dropped. Where that handle is of the pinned
    /// temporary, [`PublishedFile::number`] and [`PublishedFile::stat`]
    /// are both read from it. A pin that cannot be taken, a step of that
    /// look that fails, and a path that by that look leads to anything
    /// else (another program's entry at the name, or another folder at the
    /// path of the file's folder, renamed aside), fail nothing: the write
    /// is published, the number is `None` and the stat is the one that
    /// write answers.
    pub fn write_judged(
        workspace: &Workspace,
        rel: &str,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<PublishedFile, WriteFailure> {
        let (stat, number) = workspace
            .fs
            .write_text_judged_numbered(rel, judgment, text)?;
        Ok(PublishedFile { stat, number })
    }

    /// [`write_judged`](Self::write_judged) from the temporary `staged`
    /// made ([`Workspace::stage_atomic_stream`]), which may hold another
    /// body: the temporary then holds `text` alone. The write is
    /// [`Workspace::publish_staged_text_judged`]'s in every check, step,
    /// sync and failure, with the same pin and the same answer beside it.
    pub fn publish_staged(
        workspace: &Workspace,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<PublishedFile, WriteFailure> {
        let (stat, number) = workspace
            .fs
            .publish_staged_text_judged_numbered(staged, judgment, text)?;
        Ok(PublishedFile { stat, number })
    }
}

/// What a numbered publication left at its file's name
/// ([`Landed::write_judged`], [`Landed::publish_staged`]).
#[derive(Debug)]
pub struct PublishedFile {
    stat: FileStat,
    number: Option<FileNumber>,
}

impl PublishedFile {
    /// The stat of the file at the path after the publication and its
    /// syncs. With a [`number`](Self::number) it is the stat of the file
    /// this call wrote, read from the same handle as the number. With none
    /// it is taken by the path, as the write without a number answers it,
    /// and is of whatever file the path holds by then.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// The whole number of the file the path named at the publication's
    /// last look, made from the root with no link followed after its syncs,
    /// where that file was the temporary this publication pinned before the
    /// rename: the file this call wrote, and no file another program put at
    /// the name or under another folder at the path. `None` where the
    /// temporary could not be pinned, where a step of that look failed,
    /// and where the path led to anything else by it; the write was
    /// published all the same.
    pub fn number(&self) -> Option<FileNumber> {
        self.number
    }
}

/// What an observation that vouches for no file found, in words.
fn found(why: Unproved) -> &'static str {
    match why {
        Unproved::Spelling => "the name only in another spelling",
        Unproved::Kind => "an entry of another kind",
        Unproved::Domain => "an entry outside the root's volume",
        Unproved::Identity => "another file",
        Unproved::Bytes => "other bytes",
        Unproved::Absent => "nothing",
        Unproved::CannotBeRead => "a file a look does not read",
    }
}

#[cfg(test)]
#[path = "workspace_move_tests.rs"]
mod tests;

// The link rewrite of a move that issues its items one at a time: planning
// again the items it has not renamed yet, keeping the notes of the items it
// has, and composing what those items recorded with the rename log as it
// stands when the notes are visited.

/// The notes of the items of a move that have renamed, taken out of the
/// move's [`RewritePreview`](super::RewritePreview) item by item
/// ([`retain`](super::RewritePreview::retain)) and kept until the move's
/// link rewrite visits them: each item's pairs with the count of the rename
/// log's changes its record answered, and each note with its path at
/// planning, the planned pairs the graph knew it to link to, and the
/// identity planning took of it. A pinned note's handle stays open in it,
/// and a note recorded on the Windows folder path stays a record, holding
/// no handle, until [`reopen_records`](Self::reopen_records) opens it
/// again. Nothing else of a retained item or note changes.
///
/// A move makes one with [`new`](Self::new), retains into it after each
/// item's record, reopens what it holds as records once its last item is
/// retained ([`reopen_records`](Self::reopen_records)), marks its release
/// with [`mark_released`](Self::mark_released) while its fences still cover
/// every endpoint, and then either composes it with the log
/// ([`RewritePlan::compose`](super::RewritePlan::compose)) or, where its
/// cutoff has passed, names every note as a conflict
/// ([`into_conflicts`](Self::into_conflicts)). Dropping it lets every pin
/// go.
#[derive(Debug, Default)]
pub struct RetainedLinks {
    /// Each retained item, in the order they were retained.
    items: Vec<RetainedItem>,
    /// Each retained note, no two at one path at planning.
    candidates: Vec<RetainedCandidate>,
    /// The count of the log's changes at the move's release, once marked.
    released_at: Option<u64>,
}

/// A retained item: the pairs its rename recorded, those of them that moved
/// a file, and the count of the rename log's changes its record answered.
#[derive(Debug)]
struct RetainedItem {
    pairs: Vec<(String, String)>,
    moved: Vec<(String, String)>,
    recorded_at: u64,
}

/// A retained note, as planning listed it: its path then, the old paths of
/// the planned pairs the graph knew it to link to, whether that list can be
/// relied on to name every pair of the move it links to, whether the
/// caller's live check took its path, and its identity.
#[derive(Debug)]
struct RetainedCandidate {
    now: String,
    links_to: std::collections::BTreeSet<String>,
    vouched: bool,
    had_live: bool,
    identity: super::Identity,
}

impl RetainedLinks {
    /// A prefix that holds no item and no note, and is not marked released.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reopen each retained note planning recorded in place of pinning it,
    /// in the order the notes were retained, and keep the reopened handle
    /// as the note's identity pin where it is still the file planning read.
    /// Planning records a file only on the Windows folder path, a file a
    /// folder item of the move holds, so on any other platform, where no
    /// test seam selects that path, this has nothing to do. The rule a
    /// record is accepted by is the one
    /// [`reopen_after_record`](super::RewritePreview::reopen_after_record)
    /// documents: the handle becomes the pin only where the identity read
    /// from it equals the record's in all four fields and at most the
    /// record's length + 1 bytes read through it are exactly that length
    /// with that SHA-256. Anything else leaves the note unpinned, and the
    /// hand-out refuses it ([`ComposedPlan::targets`]), as it refuses a
    /// record this never ran for.
    ///
    /// A record is opened at the path its file has now, as far as the move
    /// knows: where a retained item moved the file, the last path the
    /// retained items gave it, whichever item the note left with; its path
    /// at planning otherwise. It is never opened at the planned destination
    /// of an item that was not retained, which another writer may hold.
    ///
    /// The caller runs it once, after the move's last item is retained and
    /// before the move lets its fences go and marks its release, under the
    /// move's share and within its cutoff. Nothing holds a caller to that
    /// order. Run between two items it pins the files of a later folder
    /// item that left as backlinks, and on Windows those handles refuse
    /// that folder's rename.
    ///
    /// `cancelled` is asked before each record and before each chunk read;
    /// once it answers yes, that record and every later one are left
    /// unpinned, with no error, since the renames stand by then. It opens
    /// and reads the file at each record's path once, takes no lock, and
    /// changes no file and nothing of any other note.
    pub fn reopen_records(&mut self, workspace: &super::Workspace, cancelled: &dyn Fn() -> bool) {
        let moved_to = destinations(&self.items);
        let stopped = std::cell::Cell::new(false);
        let stop = || {
            if !stopped.get() && cancelled() {
                stopped.set(true);
            }
            stopped.get()
        };
        for candidate in &mut self.candidates {
            let super::Identity::Recorded(record) = candidate.identity else {
                continue;
            };
            let name = moved_to
                .get(candidate.now.as_str())
                .map_or(candidate.now.as_str(), String::as_str);
            candidate.identity = super::reopen_record(workspace, name, &record, &stop);
        }
    }

    /// Mark the move's release: keep the count of the rename log's changes
    /// as it stands now, read under the log's mutex. The caller runs it
    /// while the move's fences still cover every retained endpoint, so that
    /// a change of the log counted by then cannot have touched one of them:
    /// a composition takes such a change, erased by a later clear, as no
    /// cause of doubt. Only the first call samples; a later one changes
    /// nothing, so a call made after the fences went cannot count a foreign
    /// change as fenced. A prefix never marked is composed counting from
    /// each item's own record.
    ///
    /// It takes the log's mutex for that one read, with nothing else held,
    /// and so can wait behind another thread's record, which persists the
    /// log under that mutex. It touches no file.
    pub fn mark_released(&mut self, workspace: &super::Workspace) {
        let _log = workspace
            .rename_log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.released_at.is_none() {
            self.released_at = Some(
                workspace
                    .rename_log_changes
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
        }
    }

    /// Give the prefix up, and answer every retained note as a conflict:
    /// each note's last known path, sorted, each path once. A file a
    /// retained item moved is named by the path the move last gave it, and
    /// any other note by its path at planning. It is what a link rewrite
    /// that visits nothing counts, where its cutoff passed before it could
    /// compose. Every pin is let go, its handle closed; nothing else is
    /// touched, and no lock is taken.
    pub fn into_conflicts(self) -> Vec<String> {
        let moved_to = destinations(&self.items);
        let paths: std::collections::BTreeSet<String> = self
            .candidates
            .iter()
            .map(|candidate| {
                moved_to
                    .get(candidate.now.as_str())
                    .map_or(candidate.now.as_str(), String::as_str)
                    .to_owned()
            })
            .collect();
        paths.into_iter().collect()
    }
}

impl super::RewritePreview {
    /// Move the notes of an item that has renamed out of the preview into
    /// `into`, once the item's [`record_renames`](super::Workspace::record_renames)
    /// has returned: `renamed` is the plan that renamed, matched to its
    /// planned item by its source and destination, and `recorded` the plan
    /// that record answered. It answers whether it retained an item now:
    /// `false`, with nothing changed, where the preview plans no item with
    /// that source and destination, or the one it plans was retained
    /// before.
    ///
    /// What leaves, with its identity as it stands (a pin stays open, a
    /// record of the Windows folder path stays a record): every candidate
    /// the item moves, and every candidate planning reached as a backlink
    /// or as a destination, whichever item or log entry it reached them
    /// through, so all of those leave with the first item retained. What
    /// stays is what planning reached only as the moved file of items not
    /// yet retained. The preview keeps the count of the pins and records
    /// that left and the paths now held outside it, each note's path at
    /// planning and each moved file's new path, for
    /// [`replan_suffix`](Self::replan_suffix), which lists none of those
    /// paths again and plans within what is left of the allowance; and
    /// from the first item retained, whether or not it left a path, the
    /// graph is taken to vouch for no note a later planning lists. So
    /// `retain` runs before any `replan_suffix` that follows the item's
    /// record: a replan lets go what the preview still holds, a recorded
    /// item's unretained notes included, and a `retain` after it answers
    /// `false`.
    ///
    /// `recorded` must be the answer of the record that recorded `renamed`:
    /// the item keeps that answer's count of the log's changes, by which a
    /// composition tells whether a clear of the log followed the item's
    /// record. With any other plan (one no record answered, or another
    /// record's) that is told wrongly, and the item's pairs can be taken as
    /// uncertain, its notes refused, or left untranslated. One record may
    /// record several plans, each then retained with that one answer.
    ///
    /// A move that retains never calls
    /// [`reopen_after_record`](Self::reopen_after_record), which reopens
    /// every record still in the preview, a later folder item's included:
    /// the records that left are reopened by
    /// [`RetainedLinks::reopen_records`], once, after the move's last item.
    /// `retain` reads nothing of a reservation, so it may run before or
    /// after the item's reservation is finished. It takes no lock and
    /// touches no file.
    pub fn retain(
        &mut self,
        into: &mut RetainedLinks,
        renamed: &super::RenamePlan,
        recorded: &super::RewritePlan,
    ) -> bool {
        let Some(index) = self.items.iter().position(|item| {
            !item.retained && item.from == renamed.from_path() && item.to == renamed.to_path()
        }) else {
            return false;
        };
        // The item stays, marked, so the item indices the candidates left
        // in the preview hold stay good.
        self.items[index].retained = true;
        let moved: Vec<(String, String)> = renamed
            .moved_files()
            .map(|(old, new)| (old.clone(), new.clone()))
            .collect();
        // From here on an item is retained, whether or not it leaves a path.
        let held = self
            .retained_paths
            .get_or_insert_with(std::collections::HashSet::new);
        for candidate in std::mem::take(&mut self.candidates) {
            if !(candidate.backlink || candidate.destination || candidate.moved.contains(&index)) {
                self.candidates.push(candidate);
                continue;
            }
            if matches!(
                candidate.identity,
                super::Identity::Pinned(_) | super::Identity::Recorded(_)
            ) {
                self.retained_pins += 1;
            }
            held.insert(candidate.now.clone());
            into.candidates.push(RetainedCandidate {
                now: candidate.now,
                links_to: candidate.links_to,
                vouched: candidate.vouched,
                had_live: candidate.had_live,
                identity: candidate.identity,
            });
        }
        // A file met later at a moved file's new path is that moved file:
        // no later planning takes it as a candidate of its own.
        for (_, new) in &moved {
            held.insert(new.clone());
        }
        into.items.push(RetainedItem {
            pairs: renamed.renamed().to_vec(),
            moved,
            recorded_at: recorded.recorded_at,
        });
        true
    }

    /// Plan again the link rewrite of the items of the move not yet renamed,
    /// once [`stands`](Self::stands) has answered `None`. `suffix` holds
    /// those items' plans, in the order they will be renamed; `live` and
    /// `cancelled` are as
    /// [`preview_rewrite`](super::Workspace::preview_rewrite) takes them.
    /// `workspace` must be the workspace that planned this preview, which
    /// keeps its own handle of that workspace's revision.
    ///
    /// In this order: the preview lets go all it holds, each planned item
    /// and each candidate with its identity pin; `cancelled` is asked once,
    /// before the rename log's mutex is taken, a yes being
    /// [`ChanError::Cancelled`], so a
    /// replan asked past its cutoff reads no log and waits behind no
    /// record's persistence; then `suffix` is planned as `preview_rewrite`
    /// plans from its read of the log on: the log and its revision read
    /// again under the log's mutex, one graph snapshot, and one look per
    /// candidate that is not live. No candidate is listed at a path
    /// [`retain`](Self::retain) holds outside the preview, a retained note's
    /// path at planning or a retained moved file's new path: such a path is
    /// not asked of `live`, looked at or pinned again, so what was retained
    /// of it is its only capture, a suffix item's own file included where
    /// it left as a backlink. The allowance of identity pins is the one
    /// `preview_rewrite` read for this preview, less the pins and records
    /// `retain` moved out: the descriptor table is not read again, and the
    /// preview's own pins are let go before any is taken, so the move never
    /// holds more than that one allowance, on a second replan as on the
    /// first.
    ///
    /// On `Ok` the preview holds the new planning and expects the revision
    /// it read. A reservation an earlier planning of this preview answered
    /// advances nothing this planning expects: while one is held the
    /// revision read is odd, and the preview does not stand, also once that
    /// reservation is finished. On `Err` (a cancel, or a graph that cannot
    /// be read) the preview holds no item, no candidate and no pin, and does
    /// not stand until a later call answers `Ok`; what was retained is
    /// untouched. It changes no file, no graph row, and neither the log nor
    /// its revision.
    pub fn replan_suffix(
        &mut self,
        workspace: &super::Workspace,
        suffix: &[super::RenamePlan],
        live: &dyn Fn(&str) -> bool,
        cancelled: &dyn Fn() -> bool,
    ) -> crate::error::Result<()> {
        self.candidates.clear();
        self.items.clear();
        // An odd expectation never stands: it is what the preview keeps
        // where the planning below fails.
        self.expected = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        if cancelled() {
            return Err(crate::error::ChanError::Cancelled);
        }
        let planned = workspace.plan_rewrite(
            suffix,
            self.allowance.saturating_sub(self.retained_pins),
            self.retained_paths.as_ref(),
            live,
            cancelled,
        )?;
        self.expected = planned.expected;
        self.items = planned.items;
        self.candidates = planned.candidates;
        Ok(())
    }
}

/// One read of the rename log under its mutex: the map, its revision, and
/// the two counts of its changes.
struct LogRead {
    map: std::collections::HashMap<String, String>,
    revision: u64,
    changes: u64,
    cleared_at: u64,
}

/// Read the rename log of `workspace` under one hold of its mutex, a
/// poisoned one taken as it is, with nothing else held.
fn read_log(workspace: &super::Workspace) -> LogRead {
    let log = workspace
        .rename_log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    LogRead {
        map: log.clone(),
        revision: workspace
            .rename_log_revision
            .load(std::sync::atomic::Ordering::Acquire),
        changes: workspace
            .rename_log_changes
            .load(std::sync::atomic::Ordering::Relaxed),
        cleared_at: workspace
            .rename_log_cleared_at
            .load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// Each file the retained items moved, by its first old path, mapped to the
/// last path the items gave it: a later pair that moves a file again from
/// where an earlier one left it is the same file's entry.
fn destinations(items: &[RetainedItem]) -> std::collections::HashMap<String, String> {
    // Where a file the items moved is now, mapped to its first old path.
    let mut at: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (old, new) in items.iter().flat_map(|item| &item.moved) {
        let first = at.remove(old).unwrap_or_else(|| old.clone());
        map.insert(first.clone(), new.clone());
        at.insert(new.clone(), first);
    }
    map
}

/// What the retained items' records and a read of the rename log compose
/// to: the link rewrite to visit the retained notes with, and the old paths
/// whose translation cannot be told.
struct Composition {
    plan: super::RewritePlan,
    uncertain: std::collections::BTreeSet<String>,
}

/// The map the pairs of `pairs` leave once each, in order, is redirected
/// into an empty map: every value equal to a pair's old path is made that
/// pair's new path, then the old path is set to the new one. It is made in
/// one pass from the last pair, linear in the pairs: `onward` holds where
/// the pairs after the one at hand take a path, so a pair's old path ends
/// at its new path taken through `onward`, and the first pair the walk
/// meets for an old path is that path's last.
fn closed(pairs: &[(&String, &String)]) -> std::collections::HashMap<String, String> {
    let mut onward: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (old, new) in pairs.iter().rev() {
        let last = onward.get(new.as_str()).copied().unwrap_or(new.as_str());
        onward.insert(old.as_str(), last);
        map.entry((*old).clone()).or_insert_with(|| last.to_owned());
    }
    map
}

/// Compose the pairs of `items` with `log`, the rename log as read, in the
/// order the events happened: the retained items' records first, among
/// themselves, then what the log has recorded since its last clear. Nothing
/// a retained pair says is applied to a value the log holds now. Its cost
/// is linear in the log's entries and the items' pairs, and one pass over
/// the items' distinct records for each item.
///
/// An item's record is still in the log exactly where no clear followed it,
/// which the counts say: `cleared_at` is then below the item's count. Its
/// pairs are left as the log maps them, since the log has folded every later
/// rename into them. Whether the log holds a pair's key is never that test.
///
/// For an item a clear took, the changes of the log that clear erased are
/// counted from the later of the item's record and the release mark
/// (`released_at`; a release never marked counts from the record), less the
/// retained items' own records in that span, counted as records, since one
/// record advances the count once however many plans it recorded. Where any
/// is left, a rename this move did not make and did not fence may have
/// moved the pair's file on unseen: each of the item's pairs is uncertain.
/// A pair is uncertain too where the log now holds an entry at its old
/// path, made since the clear by a rename from that name, which the one key
/// cannot tell from the pair's own file. The log's entry is left as it is.
///
/// Every other pair a clear took is closed among the items' own pairs, in
/// record order, and entered with its new path taken once through the log
/// as read. The log's own entries are never rewritten, so a newer mapping
/// whose destination reuses a pair's old path keeps its destination.
///
/// The plan's moved files are each file the items moved, taken once by its
/// first old path, at the path the composed map gives that old path. A file
/// whose old path is uncertain is left out. Where two of them come to one
/// path, two files are said to be at one name: both old paths are
/// uncertain and the path is no moved file's.
///
/// The pairs a clear took are certain together or not at all. A pair closed
/// onto an uncertain pair, or one an uncertain pair was closed onto, would
/// be taken through the log at a name that is another file's. So where any
/// old path is uncertain after all that, by any of those causes, every pair
/// entered for a clear is taken out again: its old path is uncertain, and
/// its file is no moved file of the plan. The composed map is then the log
/// as read, and a pair the log still holds applies as the log maps it.
fn composed(
    log: &std::collections::HashMap<String, String>,
    cleared_at: u64,
    released_at: Option<u64>,
    items: &[RetainedItem],
) -> Composition {
    let records: std::collections::BTreeSet<u64> =
        items.iter().map(|item| item.recorded_at).collect();
    let mut uncertain = std::collections::BTreeSet::new();
    // The pairs a clear took that nothing of their own makes uncertain, in
    // record order.
    let mut certain: Vec<(&String, &String)> = Vec::new();
    for item in items {
        if cleared_at < item.recorded_at {
            continue;
        }
        let base = item.recorded_at.max(released_at.unwrap_or(0));
        let own = records
            .iter()
            .filter(|&&at| base < at && at <= cleared_at)
            .count() as u64;
        let foreign = cleared_at.saturating_sub(base).saturating_sub(own);
        for (old, new) in &item.pairs {
            if foreign > 0 || log.contains_key(old) {
                uncertain.insert(old.clone());
            } else {
                certain.push((old, new));
            }
        }
    }
    let cleared = closed(&certain);
    let mut effective = log.clone();
    for (old, value) in &cleared {
        let onward = log.get(value).unwrap_or(value).clone();
        effective.insert(old.clone(), onward);
    }
    let heads = destinations(items);
    // Each path a moved file comes to, with the old paths that come to it.
    let mut reached: std::collections::HashMap<&String, Vec<&String>> =
        std::collections::HashMap::new();
    for old in heads.keys() {
        if uncertain.contains(old) {
            continue;
        }
        if let Some(projected) = effective.get(old) {
            reached.entry(projected).or_default().push(old);
        }
    }
    let mut view: Vec<(String, String)> = Vec::new();
    for (projected, olds) in reached {
        if olds.len() == 1 {
            view.push((olds[0].clone(), projected.clone()));
        } else {
            uncertain.extend(olds.into_iter().cloned());
        }
    }
    // Certain together or not at all: no pair entered for a clear has a key
    // the log holds, so taking each out leaves the log as read.
    if !uncertain.is_empty() {
        for old in cleared.into_keys() {
            effective.remove(&old);
            uncertain.insert(old);
        }
        view.retain(|(old, _)| !uncertain.contains(old));
    }
    let plan = super::RewritePlan::new(
        effective,
        view.iter().map(|(old, projected)| (old, projected)),
    );
    Composition { plan, uncertain }
}

impl super::RewritePlan {
    /// Compose what a move's retained items recorded with the rename log as
    /// it stands now, and answer the plan its link rewrite visits the
    /// retained notes with ([`ComposedPlan`]). `retained` is taken by
    /// value, since the pass that composes is the one that ends its pins.
    ///
    /// The log, its revision and its two counts of changes are read
    /// together under one hold of the log's mutex. An odd revision (a
    /// record is outstanding) cannot be composed with: `retained` is handed
    /// back unchanged as the `Err`, its pins still open, for the caller to
    /// try again within its cutoff or to give up
    /// ([`RetainedLinks::into_conflicts`]).
    ///
    /// The composition follows the order the events happened in, never the
    /// plan a record answered: an item whose record the log still holds is
    /// taken as the log maps it now; an item whose record a clear of the
    /// log took is entered again, its new path taken once through what the
    /// log has recorded since, where nothing says its file may have moved
    /// unseen. Where a change of the log that was neither this move's nor
    /// made before its release mark was erased by that clear, where another
    /// rename took the item's old name after the clear, or where two files
    /// the items moved come to one path, the pair is uncertain: nothing is
    /// composed from it, and the notes it concerns are refused
    /// ([`ComposedPlan::targets`], [`ComposedPlan::path_of`]).
    ///
    /// The pairs a clear took are certain together or not at all: where any
    /// pair is uncertain, by any of those causes, every pair a clear took is
    /// uncertain with it and none of them is entered, since a pair entered
    /// beside an uncertain one of the same move can be taken through the
    /// log at a name that is another file's. The composed map is then the
    /// log as it stands, and an item whose record the log still holds
    /// applies as the log maps it.
    ///
    /// One limit is the log's own, the one
    /// [`rewrite`](super::RewritePlan::rewrite) documents: where another
    /// file took the old name of a pair the log still holds and was renamed
    /// from it, that rename overwrote the pair's entry, the pair maps to
    /// that file's destination, and nothing here can tell. It reaches back
    /// through a chain: a pair a clear took follows what the log holds at
    /// its new path, so where a later item of the move renamed its file on
    /// after the clear and another file then took that middle name and was
    /// renamed from it, the earlier pair maps to that other file's
    /// destination too, with nothing uncertain.
    ///
    /// It takes the log's mutex for that one read, with nothing else held,
    /// and so can wait behind another thread's record, which persists the
    /// log under that mutex; a caller runs it under a share or an
    /// admission, never under an exclusive hold. It touches no file.
    pub fn compose(
        workspace: &super::Workspace,
        retained: RetainedLinks,
    ) -> std::result::Result<ComposedPlan, RetainedLinks> {
        let read = read_log(workspace);
        if !read.revision.is_multiple_of(2) {
            return Err(retained);
        }
        let RetainedLinks {
            items,
            candidates,
            released_at,
        } = retained;
        let composition = composed(&read.map, read.cleared_at, released_at, &items);
        let moved_to = destinations(&items);
        let notes = candidates
            .into_iter()
            .map(|candidate| {
                (
                    candidate.now,
                    ComposedNote {
                        links_to: candidate.links_to,
                        vouched: candidate.vouched,
                        had_live: candidate.had_live,
                        identity: candidate.identity,
                    },
                )
            })
            .collect();
        Ok(ComposedPlan {
            items,
            released_at,
            destinations: moved_to,
            notes,
            plan: composition.plan,
            uncertain: composition.uncertain,
            revision: read.revision,
            changes: read.changes,
            handed: false,
            refused: Vec::new(),
        })
    }
}

/// The link rewrite of a move's retained items, composed with the rename
/// log ([`RewritePlan::compose`](super::RewritePlan::compose)): the plan to
/// rewrite each note with, the notes to visit, and which of them cannot be
/// translated. It holds every retained note for its life, each pinned
/// note's handle until the note is handed out or refused.
///
/// The caller takes the notes once ([`targets`](Self::targets)), reads what
/// that refused ([`conflicts`](Self::conflicts)), and then, before each
/// note's visit and under that visit's admission, composes again where the
/// log moved ([`revalidate`](Self::revalidate)), asks where the note is now
/// ([`path_of`](Self::path_of)) and rewrites it with the current plan
/// ([`plan`](Self::plan)). A note whose `path_of` answers `None` is not
/// visited, and counting it is the caller's, as counting a pin that does
/// not match is.
#[derive(Debug)]
pub struct ComposedPlan {
    /// The retained items, for a later composition.
    items: Vec<RetainedItem>,
    /// The release mark of the retained prefix.
    released_at: Option<u64>,
    /// Each file the items moved, by its first old path, mapped to the last
    /// path the items gave it.
    destinations: std::collections::HashMap<String, String>,
    /// Every retained note, by its path at planning.
    notes: std::collections::BTreeMap<String, ComposedNote>,
    /// The last composition's link rewrite.
    plan: super::RewritePlan,
    /// The old paths the last composition could not translate.
    uncertain: std::collections::BTreeSet<String>,
    /// The log's revision the last composition read.
    revision: u64,
    /// The count of the log's changes the last composition read.
    changes: u64,
    /// The notes were handed out.
    handed: bool,
    /// What the hand-out refused, each by its last known path.
    refused: Vec<String>,
}

/// A note of a [`ComposedPlan`]: what its retained note kept, its path at
/// planning being its key.
#[derive(Debug)]
struct ComposedNote {
    links_to: std::collections::BTreeSet<String>,
    vouched: bool,
    had_live: bool,
    identity: super::Identity,
}

/// Whether the translation of the note planned at `now` is uncertain under
/// `uncertain`, the old paths that cannot be translated: its own old path
/// is one of them; or the graph vouches for what it links to and that list
/// names one of them; or the graph does not, and there is any, since a link
/// the graph never answered for may name it.
fn is_uncertain(
    uncertain: &std::collections::BTreeSet<String>,
    now: &str,
    note: &ComposedNote,
) -> bool {
    uncertain.contains(now)
        || if note.vouched {
            note.links_to.iter().any(|old| uncertain.contains(old))
        } else {
            !uncertain.is_empty()
        }
}

impl ComposedPlan {
    /// Compose again where the rename log moved since the last composition,
    /// before a note's visit and under that visit's admission. The log is
    /// read as [`RewritePlan::compose`](super::RewritePlan::compose) reads
    /// it. `None`: the revision is odd (a record is outstanding), nothing
    /// is changed, and the plan as it stands is not to be written from.
    /// `Some(false)`: the revision and the count of changes are those the
    /// last composition read, and nothing is changed. `Some(true)`: the
    /// plan and the set of uncertain pairs are replaced by a composition
    /// with the log as it stands now, so [`plan`](Self::plan) and
    /// [`path_of`](Self::path_of) answer by it from then on;
    /// [`conflicts`](Self::conflicts) and the targets handed out are not
    /// changed.
    ///
    /// It takes the log's mutex for one read, with nothing else held, and
    /// so can wait behind another thread's record, which persists the log
    /// under that mutex. It touches no file.
    pub fn revalidate(&mut self, workspace: &super::Workspace) -> Option<bool> {
        let read = read_log(workspace);
        if !read.revision.is_multiple_of(2) {
            return None;
        }
        if read.revision == self.revision && read.changes == self.changes {
            return Some(false);
        }
        let composition = composed(&read.map, read.cleared_at, self.released_at, &self.items);
        self.plan = composition.plan;
        self.uncertain = composition.uncertain;
        self.revision = read.revision;
        self.changes = read.changes;
        Some(true)
    }

    /// The link rewrite of the last composition: each note's new text is
    /// its [`rewrite`](super::RewritePlan::rewrite) at the path
    /// [`path_of`](Self::path_of) answers for it. The borrow ends at the
    /// next [`revalidate`](Self::revalidate), which may replace the plan.
    pub fn plan(&self) -> &super::RewritePlan {
        &self.plan
    }

    /// Hand the retained notes out, once, in the order of their paths at
    /// planning; a second call answers nothing and changes nothing. For
    /// each note:
    ///
    /// - one that is no file the retained items moved, planned at a path
    ///   that is such a file's last destination, is dropped and is no
    ///   conflict: the moved file is the note at that path;
    /// - one nothing proves (not live, and holding no pin: planning found
    ///   no regular file or had no allowance left, or recorded it on the
    ///   Windows folder path and no reopen made the record a pin), and one
    ///   whose translation is uncertain under this composition, is refused:
    ///   its identity is let go and its last known path joins
    ///   [`conflicts`](Self::conflicts);
    /// - any other gets a target. A file the retained items moved is never
    ///   live and takes its pin. Any other note is live where the caller's
    ///   live check took it at planning, a pin planning took of it let go,
    ///   and takes its pin otherwise.
    ///
    /// A note's translation is uncertain where its own old path is
    /// uncertain; where the graph was asked about every pair of the move
    /// for it and knows it to link to an uncertain pair; and, for a note
    /// the graph cannot vouch for (reached only as a destination of the
    /// log, or first listed by a planning made after an item was retained),
    /// where any pair is uncertain.
    ///
    /// A target's [`path`](super::RewriteTarget::path) is the note's last
    /// known path at this hand-out, by which the caller names it: a moved
    /// file's path under this composition, any other note's path at
    /// planning. It is not the visit's path once the log moves, which
    /// [`path_of`](Self::path_of) answers. No path is left out for not
    /// being a note the graph indexes: the visit answers that.
    ///
    /// It closes the handles of the notes it refuses and of the live notes
    /// it hands out, takes no lock, and reads no file.
    pub fn targets(&mut self) -> Vec<super::RewriteTarget> {
        if self.handed {
            return Vec::new();
        }
        self.handed = true;
        let taken: std::collections::HashSet<&String> = self.destinations.values().collect();
        let mut targets = Vec::new();
        for (now, note) in &mut self.notes {
            let moved = self.destinations.contains_key(now);
            if !moved && taken.contains(now) {
                continue;
            }
            let live = !moved && note.had_live;
            let certain = !self.uncertain.contains(now);
            let path = match self.destinations.get(now) {
                Some(destination) => self
                    .plan
                    .effective
                    .get(now)
                    .filter(|_| certain)
                    .unwrap_or(destination)
                    .clone(),
                None => now.clone(),
            };
            if !(live || matches!(note.identity, super::Identity::Pinned(_)))
                || is_uncertain(&self.uncertain, now, note)
            {
                note.identity = super::Identity::Unpinned;
                self.refused.push(path);
                continue;
            }
            let identity = if live {
                super::Identity::Live
            } else {
                std::mem::take(&mut note.identity)
            };
            note.identity = super::Identity::Unpinned;
            targets.push(super::RewriteTarget {
                path,
                planned_at: now.clone(),
                live,
                identity,
            });
        }
        targets
    }

    /// Where the note of `target` is under the current composition: a file
    /// the retained items moved at the path the composed map gives its old
    /// path, any other note at its path at planning. A note another rename
    /// moved since is not followed: its visit finds no file of its pin
    /// there, and the caller counts it. `None` where the note's translation
    /// is uncertain now, which the caller counts as a conflict by
    /// [`path`](super::RewriteTarget::path), and where this plan holds no
    /// note at the target's path at planning. The note is found by
    /// [`planned_at`](super::RewriteTarget::planned_at) alone. It takes no
    /// lock and reads no file.
    pub fn path_of(&self, target: &super::RewriteTarget) -> Option<String> {
        let now = target.planned_at();
        let note = self.notes.get(now)?;
        if is_uncertain(&self.uncertain, now, note) {
            return None;
        }
        let moved = self
            .plan
            .effective
            .get(now)
            .filter(|_| self.destinations.contains_key(now));
        Some(moved.map_or(now, String::as_str).to_owned())
    }

    /// What the hand-out refused, each note by its last known path then, in
    /// the order of the notes' paths at planning: empty before
    /// [`targets`](Self::targets), fixed by it, and never changed by a
    /// later composition. A note refused at its visit is the caller's to
    /// count. It takes no lock and reads no file.
    pub fn conflicts(&self) -> Vec<String> {
        self.refused.clone()
    }
}

#[cfg(test)]
#[path = "workspace_rename_log_tests.rs"]
mod rename_log_tests;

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
    /// or file id, the volume's own identity and its subvolume); the record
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
    /// is held through the rename and its syncs; then the name is looked at
    /// once with no link followed, and the pin is dropped.
    /// [`PublishedFile::number`] is that look's file number only where the
    /// name then holds the pinned temporary. A pin that cannot be taken,
    /// and a name another program gave another entry by that look, fail
    /// nothing: the write is published and the number is `None`.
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
    /// The stat of the file at the name, taken by the name after the
    /// publication and its syncs, as the write without a number answers
    /// it. It is of whatever file the name holds by then:
    /// [`number`](Self::number) tells whether that is the file this call
    /// wrote.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// The whole number of the file the name held at the publication's one
    /// look after its syncs, where that file was the temporary this
    /// publication pinned before the rename: the file this call wrote, and
    /// no file another program put at the name. `None` where the temporary
    /// could not be pinned, and where the name held anything else by that
    /// look; the write was published all the same.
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
// again the items it has not renamed yet.

impl super::RewritePreview {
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
    /// candidate that is not live. The allowance of identity pins is the one
    /// `preview_rewrite` read for this preview: the descriptor table is not
    /// read again, and the earlier pins are let go before any is taken, so
    /// the preview never holds more than that one allowance.
    ///
    /// On `Ok` the preview holds the new planning and expects the revision
    /// it read. A reservation an earlier planning of this preview answered
    /// advances nothing this planning expects: while one is held the
    /// revision read is odd, and the preview does not stand, also once that
    /// reservation is finished. On `Err` (a cancel, or a graph that cannot
    /// be read) the preview holds no item, no candidate and no pin, and does
    /// not stand until a later call answers `Ok`. It changes no file, no
    /// graph row, and neither the log nor its revision.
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
        let planned = workspace.plan_rewrite(suffix, self.allowance, live, cancelled)?;
        self.expected = planned.expected;
        self.items = planned.items;
        self.candidates = planned.candidates;
        Ok(())
    }
}

#[cfg(test)]
#[path = "workspace_rename_log_tests.rs"]
mod rename_log_tests;

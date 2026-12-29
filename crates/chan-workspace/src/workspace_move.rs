// The move facade of `Workspace`: a move of an entry of the user root that
// a crash at any point leaves recoverable, from the records it keeps in the
// workspace's editor store.

use std::sync::Arc;

use super::Workspace;
use crate::error::{ChanError, Result};
use crate::file_identity::{open_entry_at, EntryAt, Opened};
use crate::fs_ops::{self, map_cap_err};
use crate::move_intent::MoveStore;
use crate::move_volume::{classify_walks, Classified, MoveArm, MoveClass, RawDomain};
use crate::rooted_fs::{RootedFs, Way, WayEnd};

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

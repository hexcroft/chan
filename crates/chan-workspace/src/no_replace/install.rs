//! What a publication exposed, and taking exactly that back.
//!
//! A caller that publishes several entries as one operation, and the
//! directory install below, must be able to undo a partial result. Moving a
//! placed directory back, or removing it as a tree, deletes whatever another
//! writer put inside it in the meantime. So nothing exposed is ever removed
//! by subtree: a [`Placed`] lists each file and directory one publication
//! put under a visible name, with the identity it had there, and
//! [`Placed::withdraw`] removes a file only while it is still that file,
//! unwritten, and a directory only by `rmdir`, which refuses one that holds
//! anything.

#![cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "the directory install, Unix-only, is the one caller that withdraws"
    )
)]

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;

use super::{split, Ends};
use crate::file_identity::{dir_at, file_at, FileId, NodeId};

/// The error payload of a directory install that found one of its children's
/// names taken; see [`super::taken_child`].
#[derive(Debug)]
pub(super) struct TakenChild(pub(super) PathBuf);

impl std::fmt::Display for TakenChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "destination exists: {}", self.0.display())
    }
}

impl std::error::Error for TakenChild {}

/// The files and directories of a private stage, read before any of it is
/// exposed. Paths are relative to the stage; the stage itself is the empty
/// path and comes first, and every directory comes before what it holds.
pub(super) struct Manifest {
    dirs: Vec<(PathBuf, NodeId)>,
    files: Vec<(PathBuf, FileId)>,
}

/// Read the stage directory `leaf` of `parent`. A stage holds regular files
/// and directories; anything else in it is refused here, before anything is
/// exposed, because the install could not place it without replacing.
pub(super) fn scan(parent: &Dir, leaf: &OsStr) -> io::Result<Manifest> {
    let not_a_stage = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("stage is not a directory: {}", leaf.display()),
        )
    };
    let root_id = dir_at(parent, leaf)?.ok_or_else(not_a_stage)?;
    let root = parent.open_dir(leaf)?;
    let mut manifest = Manifest {
        dirs: vec![(PathBuf::new(), root_id)],
        files: Vec::new(),
    };
    let mut pending = vec![PathBuf::new()];
    while let Some(folder) = pending.pop() {
        let opened;
        let here = if folder.as_os_str().is_empty() {
            &root
        } else {
            opened = root.open_dir(&folder)?;
            &opened
        };
        let mut names = here
            .entries()?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        for name in names {
            let rel = folder.join(&name);
            if let Some(file) = file_at(here, &name)? {
                manifest.files.push((rel, file));
            } else if let Some(node) = dir_at(here, &name)? {
                manifest.dirs.push((rel.clone(), node));
                pending.push(rel);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "staged tree holds an entry that is neither a file nor a directory: {}",
                        rel.display()
                    ),
                ));
            }
        }
    }
    manifest
        .dirs
        .sort_by_key(|(rel, _)| (rel.components().count(), rel.clone()));
    Ok(manifest)
}

impl Manifest {
    /// What one rename of the whole stage to `to` exposed. The rename moves
    /// the stage directory's own inode; every entry inside keeps the
    /// identity, change time included, it was read with.
    pub(super) fn placed_whole(self, to: &Path) -> Placed {
        Placed {
            dirs: self
                .dirs
                .into_iter()
                .map(|(rel, node)| (to.join(rel), node))
                .collect(),
            files: self
                .files
                .into_iter()
                .map(|(rel, file)| (to.join(rel), file))
                .collect(),
        }
    }
}

/// Publish a staged directory without the native call: an exclusive `mkdir`
/// of the destination, then every staged directory by an exclusive `mkdir`
/// with the staged one's mode, and every staged file by
/// [`super::fallback::publish_file`], through the handle of the directory
/// just made. Each file's stage name is removed as the file is placed, so
/// the identity recorded for it is final: removing the name later would move
/// the file's change time and a withdrawal would no longer know the file. A
/// failure therefore leaves a stage without the files that were placed and
/// withdrawn; every caller discards the stage of a publication that failed.
/// On success what is left of the stage, its directories, is removed.
#[cfg(unix)]
pub(super) fn install(
    dir: &Dir,
    ends: &Ends<'_>,
    stage: &Path,
    manifest: &Manifest,
    to: &Path,
) -> io::Result<Placed> {
    use cap_std::fs::{DirBuilderExt as _, MetadataExt as _};

    // Only this `mkdir` decides that the destination was free. The parent
    // chain is the caller's, so an error here is about the leaf alone.
    let mut builder = cap_std::fs::DirBuilder::new();
    builder.mode(ends.from_dir.symlink_metadata(ends.from_leaf)?.mode() & 0o7777);
    ends.to_dir.create_dir_with(ends.to_leaf, &builder)?;
    let mut placed = Placed::nothing();
    let installed = (|| {
        let made = dir_at(ends.to_dir, ends.to_leaf)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotADirectory,
                "published directory was replaced while it was installed",
            )
        })?;
        placed.dirs.push((to.to_path_buf(), made));
        let target = ends.to_dir.open_dir(ends.to_leaf)?;
        let source = ends.from_dir.open_dir(ends.from_leaf)?;
        let taken = |error: io::Error, rel: &Path| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(io::ErrorKind::AlreadyExists, TakenChild(to.join(rel)))
            } else {
                error
            }
        };
        for (rel, _) in manifest.dirs.iter().skip(1) {
            let (parent, leaf) = split(&target, rel)?;
            let parent = parent.as_ref().unwrap_or(&target);
            // Made with the staged directory's mode, which a rename of the
            // whole stage would have carried.
            let mut builder = cap_std::fs::DirBuilder::new();
            builder.mode(source.symlink_metadata(rel)?.mode() & 0o7777);
            parent
                .create_dir_with(leaf, &builder)
                .map_err(|error| taken(error, rel))?;
            if let Some(node) = dir_at(parent, leaf)? {
                placed.dirs.push((to.join(rel), node));
            }
        }
        for (rel, staged) in &manifest.files {
            hook!(InstallFile)?;
            let (from_parent, leaf) = split(&source, rel)?;
            let (to_parent, _) = split(&target, rel)?;
            let to_dir = to_parent.as_ref().unwrap_or(&target);
            let child = Ends {
                from_dir: from_parent.as_ref().unwrap_or(&source),
                from_leaf: leaf,
                to_dir,
                to_leaf: leaf,
            };
            let copy = super::fallback::publish_file(&child, staged.node(), true)
                .map_err(|error| taken(error, rel))?;
            let now = match copy {
                Some(copy) => Some(copy),
                None => looked_at_once(to_dir, leaf, staged),
            };
            if let Some(now) = now {
                placed.files.push((to.join(rel), now));
            }
        }
        Ok(())
    })();
    match installed {
        Ok(()) => {
            if let Err(error) = dir.remove_dir_all(stage) {
                tracing::warn!(stage = %stage.display(), %error, "published stage left behind");
            }
            Ok(placed)
        }
        Err(error) => {
            let _ = hook!(InstallFailed);
            placed.withdraw(dir);
            Err(error)
        }
    }
}

/// The identity of a file just placed by a rename or a link, read in one
/// look right after: placing it moved its change time, so that mark cannot
/// come from the stage. It is taken only while the entry is still the staged
/// file, unwritten; one that is not is no longer this publication's and is
/// never withdrawn.
fn looked_at_once(to_dir: &Dir, to_leaf: &OsStr, staged: &FileId) -> Option<FileId> {
    match file_at(to_dir, to_leaf) {
        Ok(Some(now)) if now.same_file_unwritten(staged) => Some(now),
        _ => None,
    }
}

/// What one publication put under visible names, each with the identity it
/// had there. Paths are relative to the root handle the publication used.
#[derive(Debug)]
pub(crate) struct Placed {
    /// Parents before children.
    dirs: Vec<(PathBuf, NodeId)>,
    files: Vec<(PathBuf, FileId)>,
}

impl Placed {
    pub(super) fn nothing() -> Self {
        Self {
            dirs: Vec::new(),
            files: Vec::new(),
        }
    }

    pub(super) fn file(to: &Path, file: FileId) -> Self {
        Self {
            dirs: Vec::new(),
            files: vec![(to.to_path_buf(), file)],
        }
    }

    /// The file a rename or a link just gave the name `to`, which `staged`
    /// identified in its stage.
    pub(super) fn placed_file(to_dir: &Dir, to_leaf: &OsStr, to: &Path, staged: &FileId) -> Self {
        match looked_at_once(to_dir, to_leaf, staged) {
            Some(now) => Self::file(to, now),
            None => Self::nothing(),
        }
    }

    /// Take back what this publication exposed and nothing else, deepest
    /// first. A file is removed only while its name still holds the file
    /// placed there, with its length, modification time and change time as
    /// they were; a directory only when it is still the directory made and
    /// `rmdir` finds it empty. Everything else stays where it is and is
    /// named in a warning: it is another writer's, or holds another
    /// writer's work.
    pub(crate) fn withdraw(self, dir: &Dir) {
        for (rel, file) in self.files.iter().rev() {
            withdraw_file(dir, rel, file);
        }
        for (rel, node) in self.dirs.iter().rev() {
            withdraw_dir(dir, rel, node);
        }
    }
}

fn withdraw_dir(dir: &Dir, rel: &Path, node: &NodeId) {
    let Ok((parent, leaf)) = split(dir, rel) else {
        return;
    };
    let parent = parent.as_ref().unwrap_or(dir);
    if !matches!(dir_at(parent, leaf), Ok(Some(now)) if now == *node) {
        tracing::warn!(path = %rel.display(), "published directory kept: it was replaced");
        return;
    }
    if let Err(error) = parent.remove_dir(leaf) {
        tracing::warn!(path = %rel.display(), %error, "published directory kept: it is not empty");
    }
}

fn withdraw_file(dir: &Dir, rel: &Path, file: &FileId) {
    let Ok((parent, leaf)) = split(dir, rel) else {
        return;
    };
    let parent = parent.as_ref().unwrap_or(dir);
    if !matches!(file_at(parent, leaf), Ok(Some(now)) if now == *file) {
        tracing::warn!(path = %rel.display(), "published file kept: it was changed or replaced");
        return;
    }
    let _ = hook!(WithdrawLooked);
    // The entry is taken to a private name before it is judged a last time
    // and removed, so that what is unlinked is what was looked at, not
    // whatever has the visible name an instant later.
    let hidden = match take_aside(parent, leaf) {
        Ok(hidden) => hidden,
        Err(error) => {
            tracing::warn!(path = %rel.display(), %error, "published file kept: it could not be taken aside");
            return;
        }
    };
    let hidden = OsStr::new(&hidden);
    // The move aside changed the change time, so the last judgment is by
    // file, length and modification time.
    if matches!(file_at(parent, hidden), Ok(Some(now)) if now.same_file_unwritten(file)) {
        if let Err(error) = parent.remove_file(hidden) {
            tracing::warn!(path = %rel.display(), ?hidden, %error, "withdrawn file left under its private name");
        }
        return;
    }
    // Another writer's entry took the name between the look and the move.
    // It goes back by a call that refuses a taken name, never by a
    // directory move.
    let put_back = (0..=BESIDE_NAMES).find_map(|attempt| {
        let name = match attempt {
            0 => leaf.to_os_string(),
            n => crate::rooted_fs::beside_leaf(leaf, n),
        };
        let back = super::publish_inode_at(&Ends {
            from_dir: parent,
            from_leaf: hidden,
            to_dir: parent,
            to_leaf: &name,
        });
        match back {
            Ok(()) => Some(Ok(name)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
            Err(error) => Some(Err(error)),
        }
    });
    match put_back {
        Some(Ok(name)) if name == leaf => {}
        Some(Ok(name)) => {
            tracing::warn!(path = %rel.display(), kept_as = ?name, "an entry that replaced a published file was kept beside its name");
        }
        Some(Err(error)) => {
            tracing::warn!(path = %rel.display(), ?hidden, %error, "an entry that replaced a published file is left under a private name");
        }
        None => {
            tracing::warn!(path = %rel.display(), ?hidden, "an entry that replaced a published file is left under a private name: every name beside it was taken");
        }
    }
}

/// How many `<stem> copy N<ext>` names a withdrawal tries for an entry whose
/// own name was taken again while it was aside.
const BESIDE_NAMES: u32 = 16;

/// Move the entry `leaf` to a fresh private name in `parent` and answer the
/// name. On Unix it is renamed onto an empty file made for it, so the kernel
/// refuses a directory put at the name an instant before (`ENOTDIR`) and
/// leaves it where it is.
#[cfg(unix)]
fn take_aside(parent: &Dir, leaf: &OsStr) -> io::Result<String> {
    let hidden = crate::fs_ops::claim_hidden(parent)?;
    if let Err(error) = parent.rename(leaf, parent, &hidden) {
        if let Err(cleanup) = parent.remove_file(&hidden) {
            tracing::warn!(?hidden, %cleanup, "private name left behind");
        }
        return Err(error);
    }
    Ok(hidden)
}

/// Windows moves by the native call, which refuses an existing destination
/// and moves a directory as readily as a file; the judgment that follows
/// tells them apart, and the same call moves a directory back.
#[cfg(windows)]
fn take_aside(parent: &Dir, leaf: &OsStr) -> io::Result<String> {
    let ((), hidden) = crate::fs_ops::with_fresh_name(|name| {
        match super::native(&Ends {
            from_dir: parent,
            from_leaf: leaf,
            to_dir: parent,
            to_leaf: OsStr::new(name),
        }) {
            super::Native::Done(result) => result,
            super::Native::Unsupported => Err(super::no_arm()),
        }
    })?;
    Ok(hidden)
}

#[cfg(not(any(unix, windows)))]
fn take_aside(_parent: &Dir, _leaf: &OsStr) -> io::Result<String> {
    Err(super::no_arm())
}

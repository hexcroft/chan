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
//!
//! A placed directory is held open from right after it got its name, and
//! what is below it is reached through that handle, never through its name:
//! another writer can rename the directory away and put another at its name,
//! and a name-based walk would then check, sync or withdraw the other
//! writer's directory. [`Placed::settle`] is the check and the sync a caller
//! runs before it treats a publication as final, and [`Placed::confirm`] the
//! same check without a sync, which a caller runs after its last sync, right
//! before it acts on the publication being final. Both judge a placed file as
//! the rollback does: by its length, modification time and change time.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;

use super::{split, Ends};
use crate::file_identity::{dir_at, file_at, open_dir_at, FileId, NodeId};

/// The error payload of an entry a publication placed that is no longer
/// where it was placed; see [`super::moved`].
#[derive(Debug)]
pub(super) struct Moved(pub(super) PathBuf);

impl std::fmt::Display for Moved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a published entry was moved, replaced or changed before it was final: {}",
            self.0.display()
        )
    }
}

impl std::error::Error for Moved {}

/// The error payload of a directory install that found one of its children's
/// names taken; see [`super::taken_child`].
#[derive(Debug)]
pub(super) struct TakenChild(
    #[cfg_attr(not(unix), allow(dead_code, reason = "only the install names one"))]
    pub(super)  PathBuf,
);

impl std::fmt::Display for TakenChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "destination exists: {}", self.0.display())
    }
}

impl std::error::Error for TakenChild {}

/// The files and directories of a private stage, read before any of it is
/// exposed. Paths are relative to the stage; the stage itself is the empty
/// path and comes first, and every directory comes before what it holds.
/// Two reads of one stage that nothing changed in between are equal: the
/// directories are sorted and the files listed in the order of one walk
/// over names sorted in each directory.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Manifest {
    dirs: Vec<(PathBuf, NodeId)>,
    files: Vec<(PathBuf, FileId)>,
}

/// Read the stage directory `leaf` of `parent`. A stage holds regular files
/// and directories; anything else in it is refused here, before anything is
/// exposed, because the install could not place it without replacing.
pub(crate) fn scan(parent: &Dir, leaf: &OsStr) -> io::Result<Manifest> {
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
    /// What one rename of the whole stage to `to_leaf` in `to_dir` (`to`,
    /// relative to the publication's base) exposed. The rename moves the
    /// stage directory's own inode; every entry inside keeps the identity,
    /// change time included, it was read with. The directory is opened right
    /// after the rename, without following a link, and kept when it is the
    /// stage's own.
    pub(super) fn placed_whole(self, to_dir: &Dir, to_leaf: &OsStr, to: &Path) -> Placed {
        let mut dirs = self.dirs.into_iter();
        let Some((_, node)) = dirs.next() else {
            return Placed::nothing();
        };
        // Without the handle the publication can be neither settled nor
        // withdrawn below its top, which then refuses it as moved.
        let handle = open_dir_at(to_dir, to_leaf, node).unwrap_or_else(|error| {
            tracing::warn!(path = %to.display(), %error, "published directory could not be held open");
            None
        });
        Placed {
            to: to.to_path_buf(),
            top: Top::Dir(PlacedDir {
                node,
                handle,
                dirs: dirs.collect(),
                files: self.files,
            }),
        }
    }
}

/// Publish a staged directory without the native call: an exclusive `mkdir`
/// of the destination, then every staged directory by an exclusive `mkdir`
/// with the staged one's mode, and every staged file by
/// [`super::fallback::publish_file`]. Nothing below the destination is
/// reached by its name from the destination's parent: the destination is
/// opened once, right after its `mkdir`, and every directory below it is
/// opened from its parent's handle without following a link and checked to
/// be the directory just made, so a directory another writer moves or
/// replaces meanwhile never receives a staged file. Each file's stage name
/// is removed as the file is placed, so the identity recorded for it is
/// final: removing the name later would move the file's change time and a
/// withdrawal would no longer know the file. A failure therefore leaves a
/// stage without the files that were placed and withdrawn; every caller
/// discards the stage of a publication that failed. On success what is left
/// of the stage, its directories, is removed. `stage` is relative to
/// `stage_dir`, and `to` to `to_base`.
#[cfg(unix)]
pub(super) fn install(
    stage_dir: &Dir,
    ends: &Ends<'_>,
    stage: &Path,
    manifest: &Manifest,
    to_base: &Dir,
    to: &Path,
) -> io::Result<Placed> {
    use cap_std::fs::{DirBuilderExt as _, MetadataExt as _};

    // Only this `mkdir` decides that the destination was free. The parent
    // chain is the caller's, so an error here is about the leaf alone.
    let mut builder = cap_std::fs::DirBuilder::new();
    builder.mode(ends.from_dir.symlink_metadata(ends.from_leaf)?.mode() & 0o7777);
    ends.to_dir.create_dir_with(ends.to_leaf, &builder)?;
    let made = dir_at(ends.to_dir, ends.to_leaf)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotADirectory,
            "published directory was replaced while it was installed",
        )
    })?;
    let mut placed = PlacedDir {
        node: made,
        handle: None,
        dirs: Vec::new(),
        files: Vec::new(),
    };
    let installed = match open_dir_at(ends.to_dir, ends.to_leaf, made) {
        Ok(Some(top)) => {
            let installed = place_below(&top, ends, manifest, to, &mut placed);
            placed.handle = Some(top);
            installed
        }
        Ok(None) => Err(super::moved(to.to_path_buf())),
        Err(error) => Err(error),
    };
    let placed = Placed {
        to: to.to_path_buf(),
        top: Top::Dir(placed),
    };
    match installed {
        Ok(()) => {
            if let Err(error) = stage_dir.remove_dir_all(stage) {
                tracing::warn!(stage = %stage.display(), %error, "published stage left behind");
            }
            Ok(placed)
        }
        Err(error) => {
            let _ = hook!(InstallFailed);
            placed.withdraw(to_base);
            Err(error)
        }
    }
}

/// Make every staged directory below the destination `top`, then place
/// every staged file, recording each in `placed`.
#[cfg(unix)]
fn place_below(
    top: &Dir,
    ends: &Ends<'_>,
    manifest: &Manifest,
    to: &Path,
    placed: &mut PlacedDir,
) -> io::Result<()> {
    let source = ends.from_dir.open_dir(ends.from_leaf)?;
    let taken = |error: io::Error, rel: &Path| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            io::Error::new(io::ErrorKind::AlreadyExists, TakenChild(to.join(rel)))
        } else {
            error
        }
    };
    make_dirs(top, &source, Path::new(""), manifest, to, placed)
        .map_err(|(error, rel)| taken(error, &rel))?;
    // The folder the last file went to, reached again only when the next
    // file goes elsewhere.
    let mut here: Option<(&Path, Here<'_>)> = None;
    for (rel, staged) in &manifest.files {
        hook!(InstallFile)?;
        let folder = parent_of(rel);
        if here.as_ref().is_none_or(|(at, _)| *at != folder) {
            here = reach(top, &placed.dirs, folder)?.map(|reached| (folder, reached));
        }
        let to_dir: &Dir = here
            .as_ref()
            .map(|(_, reached)| &**reached)
            .ok_or_else(|| super::moved(to.join(folder)))?;
        let (from_parent, leaf) = split(&source, rel)?;
        let child = Ends {
            from_dir: from_parent.as_ref().unwrap_or(&source),
            from_leaf: leaf,
            to_dir,
            to_leaf: leaf,
        };
        let copy = super::fallback::publish_file(&child, staged.node(), true, true)
            .map_err(|error| taken(error, rel))?;
        // A file that is not the staged one at the look right after its link
        // is not known to be this install's: the install cannot vouch for
        // its tree and stops.
        let now = match copy {
            Some(copy) => copy,
            None => {
                looked_at_once(to_dir, leaf, staged).ok_or_else(|| super::moved(to.join(rel)))?
            }
        };
        placed.files.push((rel.clone(), now));
    }
    Ok(())
}

/// Make the staged directories directly in the folder `here` below the
/// destination, through its handle `here_dir`, each with the staged one's
/// mode, and then what each holds, through the handle of the directory just
/// made. At most one handle per level is open. An error comes with the
/// directory it is about.
#[cfg(unix)]
fn make_dirs(
    here_dir: &Dir,
    source: &Dir,
    here: &Path,
    manifest: &Manifest,
    to: &Path,
    placed: &mut PlacedDir,
) -> Result<(), (io::Error, PathBuf)> {
    use cap_std::fs::{DirBuilderExt as _, MetadataExt as _};

    for (rel, _) in manifest.dirs.iter().skip(1) {
        if parent_of(rel) != here {
            continue;
        }
        let at = |error: io::Error| (error, rel.clone());
        let leaf = leaf_of(rel).map_err(at)?;
        let mut builder = cap_std::fs::DirBuilder::new();
        builder.mode(source.symlink_metadata(rel).map_err(at)?.mode() & 0o7777);
        here_dir.create_dir_with(leaf, &builder).map_err(at)?;
        let node = dir_at(here_dir, leaf)
            .map_err(at)?
            .ok_or_else(|| at(super::moved(to.join(rel))))?;
        placed.dirs.push((rel.clone(), node));
        let made = open_dir_at(here_dir, leaf, node)
            .map_err(at)?
            .ok_or_else(|| at(super::moved(to.join(rel))))?;
        make_dirs(&made, source, rel, manifest, to, placed)?;
    }
    Ok(())
}

/// The identity of a file just placed by a rename or a link, read in one
/// look right after: placing it moved its change time, so that mark cannot
/// come from the stage. It is taken only while the entry is still the staged
/// file, unwritten; one that is not is no longer this publication's and is
/// never withdrawn.
fn looked_at_once(to_dir: &Dir, to_leaf: &OsStr, staged: &FileId) -> Option<FileId> {
    let _ = hook!(Placed);
    match file_at(to_dir, to_leaf) {
        Ok(Some(now)) if now.same_file_unwritten(staged) => Some(now),
        _ => None,
    }
}

/// What one publication put under visible names, each with the identity it
/// had there, and, for a directory, the open handle of that directory, so
/// that what is below it is reached through the directory itself and never
/// through a name another writer could have given to another directory.
#[derive(Debug)]
pub(crate) struct Placed {
    /// Where the publication's top entry is, relative to the base handle the
    /// publication used.
    to: PathBuf,
    top: Top,
}

#[derive(Debug)]
enum Top {
    /// An untracked publication's receipt.
    Nothing,
    File(FileId),
    /// A tracked file publication whose name, at the look right after the
    /// placement, held something other than the staged file: what is there
    /// is not known to be this publication's, so it is neither settled nor
    /// withdrawn.
    Unproven,
    Dir(PlacedDir),
}

/// A directory a publication placed, and what it placed below it.
#[derive(Debug)]
struct PlacedDir {
    node: NodeId,
    /// The directory, opened without following a link right after it got its
    /// name, and kept only when it was the directory `node`.
    handle: Option<Dir>,
    /// The directories below it, relative to it, parents before children.
    dirs: Vec<(PathBuf, NodeId)>,
    /// The files below it, relative to it.
    files: Vec<(PathBuf, FileId)>,
}

impl Placed {
    pub(super) fn nothing() -> Self {
        Self {
            to: PathBuf::new(),
            top: Top::Nothing,
        }
    }

    pub(super) fn file(to: &Path, file: FileId) -> Self {
        Self {
            to: to.to_path_buf(),
            top: Top::File(file),
        }
    }

    /// The file a rename or a link just gave the name `to`, which `staged`
    /// identified in its stage; [`Top::Unproven`] when the name no longer
    /// holds it at the look right after.
    pub(super) fn placed_file(to_dir: &Dir, to_leaf: &OsStr, to: &Path, staged: &FileId) -> Self {
        match looked_at_once(to_dir, to_leaf, staged) {
            Some(now) => Self::file(to, now),
            None => Self {
                to: to.to_path_buf(),
                top: Top::Unproven,
            },
        }
    }

    /// The barrier before a caller treats this publication as final: check
    /// that everything it placed is still where it was placed, and make the
    /// directories it placed durable. In order: the top-level name in `base`
    /// still holds the entry placed there; every directory placed below it,
    /// opened from its parent's handle without following a link, starting at
    /// the handle held for the top, is the directory made, and every file
    /// placed, looked at through its parent's handle, is the file placed,
    /// with its length, modification time and change time as they were;
    /// each of those directories is synced after what is below it, and the
    /// top last. Syncing the directory that holds the top-level name is the
    /// caller's. A mismatch is a [`super::moved`] error naming the path, and
    /// nothing after it is synced; so is a file publication that could not
    /// be identified right after it was placed. At most one handle per level
    /// of the tree is open at a time.
    pub(crate) fn settle(&self, base: &Dir) -> io::Result<()> {
        self.walk(base, Pass::Settle)
    }

    /// [`settle`](Self::settle)'s check alone, reading and syncing nothing
    /// else: the last look a caller takes, after every sync it runs, before
    /// it acts on the publication being final. Another writer can remove,
    /// replace or change a placed entry while the directories are synced,
    /// after the settle looked at it.
    pub(crate) fn confirm(&self, base: &Dir) -> io::Result<()> {
        self.walk(base, Pass::Confirm)
    }

    /// Look at everything this publication placed, through `base` and the
    /// handles held below the top, and sync what `pass` syncs.
    fn walk(&self, base: &Dir, pass: Pass) -> io::Result<()> {
        let moved = || super::moved(self.to.clone());
        let (parent, leaf) = match &self.top {
            Top::Nothing => return Ok(()),
            Top::Unproven => return Err(moved()),
            _ => split(base, &self.to).map_err(|error| gone_or(error, moved))?,
        };
        let parent = parent.as_ref().unwrap_or(base);
        match &self.top {
            Top::Nothing | Top::Unproven => Ok(()),
            Top::File(file) => still_placed(parent, leaf, file, moved),
            Top::Dir(placed) => {
                if !matches!(dir_at(parent, leaf), Ok(Some(now)) if now == placed.node) {
                    return Err(moved());
                }
                let top = placed.handle.as_ref().ok_or_else(moved)?;
                placed.walk_below(top, Path::new(""), &self.to, pass)?;
                pass.sync(top)
            }
        }
    }

    /// Take back what this publication exposed and nothing else, deepest
    /// first. A file is removed only while its name still holds the file
    /// placed there, with its length, modification time and change time as
    /// they were; a directory only when it is still the directory made and
    /// `rmdir` finds it empty. What is below a placed directory is reached
    /// through the handle held for it, so a directory another writer moved
    /// away is emptied of what this publication placed in it and is itself
    /// left where it was moved; its name in `base` is removed only while it
    /// still holds that directory. Everything else stays where it is and is
    /// named in a warning: it is another writer's, or holds another writer's
    /// work.
    pub(crate) fn withdraw(self, base: &Dir) {
        let Self { to, top } = self;
        let (parent, leaf) = match &top {
            Top::Nothing => return,
            Top::Unproven => {
                tracing::warn!(path = %to.display(), "published entry kept: it was never identified as this publication's");
                return;
            }
            _ => match split(base, &to) {
                Ok(split) => split,
                Err(error) => {
                    tracing::warn!(path = %to.display(), %error, "published entry kept: its folder cannot be opened");
                    return;
                }
            },
        };
        let parent = parent.as_ref().unwrap_or(base);
        match top {
            Top::Nothing | Top::Unproven => {}
            Top::File(file) => withdraw_file(parent, leaf, &to, &file),
            Top::Dir(placed) => {
                placed.withdraw_below(&to);
                if !matches!(dir_at(parent, leaf), Ok(Some(now)) if now == placed.node) {
                    tracing::warn!(path = %to.display(), "published directory kept where it is: it was moved away or replaced");
                    return;
                }
                // Windows does not remove a directory this process holds
                // open, so the handle is closed first.
                drop(placed.handle);
                if let Err(error) = parent.remove_dir(leaf) {
                    tracing::warn!(path = %to.display(), %error, "published directory kept: it is not empty");
                }
            }
        }
    }
}

/// Which of [`Placed::settle`] and [`Placed::confirm`] a walk is.
#[derive(Clone, Copy)]
enum Pass {
    Settle,
    Confirm,
}

impl Pass {
    /// Sync a placed directory once what is below it was looked at, when
    /// this pass syncs.
    fn sync(self, dir: &Dir) -> io::Result<()> {
        match self {
            Self::Settle => super::sync_dir(dir),
            Self::Confirm => Ok(()),
        }
    }
}

/// Whether `leaf` in `parent`, looked at without following a link, is still
/// the file `placed` with every mark as it was: the rollback's test, so that
/// what a pass accepts the rollback would still know as this publication's.
fn still_placed(
    parent: &Dir,
    leaf: &OsStr,
    placed: &FileId,
    moved: impl FnOnce() -> io::Error,
) -> io::Result<()> {
    match file_at(parent, leaf) {
        Ok(Some(now)) if now == *placed => Ok(()),
        Ok(_) => Err(moved()),
        Err(error) => Err(gone_or(error, moved)),
    }
}

impl PlacedDir {
    /// [`Placed::walk`] below the folder `here`, which is open as
    /// `here_dir`.
    fn walk_below(&self, here_dir: &Dir, here: &Path, to: &Path, pass: Pass) -> io::Result<()> {
        for (rel, file) in &self.files {
            if parent_of(rel) != here {
                continue;
            }
            still_placed(here_dir, leaf_of(rel)?, file, || super::moved(to.join(rel)))?;
        }
        for (rel, node) in &self.dirs {
            if parent_of(rel) != here {
                continue;
            }
            let child = open_dir_at(here_dir, leaf_of(rel)?, *node)?
                .ok_or_else(|| super::moved(to.join(rel)))?;
            self.walk_below(&child, rel, to, pass)?;
            pass.sync(&child)?;
        }
        Ok(())
    }

    /// Withdraw what was placed below the directory, through the handle held
    /// for it.
    fn withdraw_below(&self, to: &Path) {
        let Some(top) = &self.handle else {
            if !(self.dirs.is_empty() && self.files.is_empty()) {
                tracing::warn!(path = %to.display(), "what was published inside a directory is kept: the directory could not be held");
            }
            return;
        };
        for (rel, file) in self.files.iter().rev() {
            let label = to.join(rel);
            if let Some((parent, leaf)) = self.reach_parent(top, rel, &label) {
                withdraw_file(&parent, leaf, &label, file);
            }
        }
        for (rel, node) in self.dirs.iter().rev() {
            let label = to.join(rel);
            if let Some((parent, leaf)) = self.reach_parent(top, rel, &label) {
                withdraw_dir(&parent, leaf, &label, node);
            }
        }
    }

    /// The folder that holds `rel`, reached from `top`, and `rel`'s name in
    /// it; `None`, with a warning naming `label`, when it cannot be.
    fn reach_parent<'a, 'p>(
        &self,
        top: &'a Dir,
        rel: &'p Path,
        label: &Path,
    ) -> Option<(Here<'a>, &'p OsStr)> {
        let reached = leaf_of(rel).and_then(|leaf| {
            Ok(reach(top, &self.dirs, parent_of(rel))?.map(|parent| (parent, leaf)))
        });
        match reached {
            Ok(Some(reached)) => Some(reached),
            Ok(None) => {
                tracing::warn!(path = %label.display(), "published entry kept: the directory that holds it was moved away or replaced");
                None
            }
            Err(error) => {
                tracing::warn!(path = %label.display(), %error, "published entry kept: the directory that holds it cannot be opened");
                None
            }
        }
    }
}

/// A placed directory reached from the top one's handle: that handle, or a
/// directory opened below it.
enum Here<'a> {
    Top(&'a Dir),
    Below(Dir),
}

impl std::ops::Deref for Here<'_> {
    type Target = Dir;

    fn deref(&self) -> &Dir {
        match self {
            Self::Top(dir) => dir,
            Self::Below(dir) => dir,
        }
    }
}

/// Open the placed folder `rel` below `top`, one level at a time from the
/// handle above it, without following a link, each checked to be the
/// directory `dirs` recorded for it. `Ok(None)` is one that no longer is.
fn reach<'a>(top: &'a Dir, dirs: &[(PathBuf, NodeId)], rel: &Path) -> io::Result<Option<Here<'a>>> {
    let mut here = Here::Top(top);
    let mut so_far = PathBuf::new();
    for part in rel.components() {
        so_far.push(part);
        let Some((_, node)) = dirs.iter().find(|(placed, _)| *placed == so_far) else {
            return Ok(None);
        };
        match open_dir_at(&here, part.as_os_str(), *node)? {
            Some(next) => here = Here::Below(next),
            None => return Ok(None),
        }
    }
    Ok(Some(here))
}

/// The folder a path below a placed directory is in, the empty path for the
/// directory itself.
fn parent_of(rel: &Path) -> &Path {
    rel.parent().unwrap_or(Path::new(""))
}

fn leaf_of(rel: &Path) -> io::Result<&OsStr> {
    rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no final name: {}", rel.display()),
        )
    })
}

/// A look at a placed entry that failed because the entry, or the folder on
/// the way to it, is gone or is something else now: another writer moved
/// it. Any other failure is its own.
fn gone_or(error: io::Error, moved: impl FnOnce() -> io::Error) -> io::Error {
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) {
        moved()
    } else {
        error
    }
}

fn withdraw_dir(parent: &Dir, leaf: &OsStr, label: &Path, node: &NodeId) {
    if !matches!(dir_at(parent, leaf), Ok(Some(now)) if now == *node) {
        tracing::warn!(path = %label.display(), "published directory kept: it was replaced");
        return;
    }
    if let Err(error) = parent.remove_dir(leaf) {
        tracing::warn!(path = %label.display(), %error, "published directory kept: it is not empty");
    }
}

fn withdraw_file(parent: &Dir, leaf: &OsStr, label: &Path, file: &FileId) {
    if still_placed(parent, leaf, file, || super::moved(label.to_path_buf())).is_err() {
        tracing::warn!(path = %label.display(), "published file kept: it was changed or replaced");
        return;
    }
    let _ = hook!(WithdrawLooked);
    // The entry is taken to a private name before it is judged a last time
    // and removed, so that what is unlinked is what was looked at, not
    // whatever has the visible name an instant later.
    let hidden = match take_aside(parent, leaf) {
        Ok(hidden) => hidden,
        Err(error) => {
            tracing::warn!(path = %label.display(), %error, "published file kept: it could not be taken aside");
            return;
        }
    };
    let hidden = OsStr::new(&hidden);
    // The move aside changed the change time, so the last judgment is by
    // file, length and modification time.
    if matches!(file_at(parent, hidden), Ok(Some(now)) if now.same_file_unwritten(file)) {
        if let Err(error) = parent.remove_file(hidden) {
            tracing::warn!(path = %label.display(), ?hidden, %error, "withdrawn file left under its private name");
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
            tracing::warn!(path = %label.display(), kept_as = ?name, "an entry that replaced a published file was kept beside its name");
        }
        Some(Err(error)) => {
            tracing::warn!(path = %label.display(), ?hidden, %error, "an entry that replaced a published file is left under a private name");
        }
        None => {
            tracing::warn!(path = %label.display(), ?hidden, "an entry that replaced a published file is left under a private name: every name beside it was taken");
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

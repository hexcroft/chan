//! Giving an entry a name without replacing whatever has that name.
//!
//! Checking that a destination is free and then calling rename(2) loses to a
//! writer that creates the destination in between, because rename replaces an
//! existing file or empty directory. Every arm here but two ends in a call
//! the OS itself refuses when the destination exists, so a lost race surfaces
//! as `ErrorKind::AlreadyExists` and the other writer's entry is kept. The two
//! are the fallback's directory move, a check and a plain rename under a
//! lock, with the limits described below, and the fallback of
//! [`move_owned`], the same check and rename for a destination no other
//! writer makes, which [`move_to_visible`] also takes for an entry the
//! filesystem has no hard link to refuse by.
//!
//! Two jobs are kept apart, because what is safe for one loses data in the
//! other:
//!
//! - [`publish`] names a [`PrivateStage`]: an entry this process made under a
//!   reserved name no other writer knows. Nothing can be writing it, so it
//!   may be linked and unlinked, or copied.
//! - [`move_entry`] renames a live entry, one another writer may be replacing
//!   or writing right now. It moves the entry itself, never a copy, and never
//!   unlinks a name it has not first taken to a private one.
//!
//! [`publish_inode`] is the narrow third: an entry held under a private name
//! that programs may still have open, so it keeps its inode and is never
//! copied. [`move_to_visible`] is its counterpart for a name the caller owns
//! and records: the entry is linked to its visible name before it loses the
//! owned one, so it is never under a name nothing records.
//!
//! # The native arm
//!
//! - Linux, Android: `renameat2(RENAME_NOREPLACE)`. A filesystem without the
//!   flag answers `EINVAL`, and a kernel before 3.15 or a seccomp filter
//!   answers `ENOSYS`; both take the fallback.
//! - macOS, iOS: `renameatx_np(RENAME_EXCL)`. Its rename(2) page says the
//!   flag, "on file systems that support it, will cause EEXIST to be returned
//!   if the destination already exists", and that `ENOTSUP` means "flags has
//!   a value that is not supported by the file system", which takes the
//!   fallback.
//! - Windows: `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` fails when
//!   the destination exists, file or directory. Without
//!   `MOVEFILE_COPY_ALLOWED` a move to another volume fails as
//!   `ERROR_NOT_SAME_DEVICE` instead of copying, which callers already read
//!   as a cross-device move. The call takes paths, so each parent is opened
//!   through the capability handle and named by that open handle's final
//!   path, as cap-std's own rename does. Windows has no other arm.
//! - FreeBSD and every other Unix: rename(2) offers no such flag (the FreeBSD
//!   page documents only "If to exists, it is first removed"), so the
//!   fallback is the only arm.
//!
//! # The fallback, on Unix
//!
//! What runs where the native call is missing depends on the job:
//!
//! - Publishing a file: `linkat` then `unlinkat` of the stage name; `EPERM`
//!   while the destination name exists is a taken name, as sshfs answers
//!   one. Where the filesystem has no hard links, an exclusive create of the
//!   destination, written in place from the stage opened without following
//!   a link; the stage is removed only once the destination is proved to be
//!   the created file at the length copied, read back as the bytes copied
//!   for a publication that records what it placed, the name looked at last.
//! - Publishing a directory: an exclusive `mkdir` of the destination, then
//!   each staged directory by an exclusive `mkdir` and each staged file as
//!   above, inside it. A reader can list the directory before its last file.
//! - Moving a regular file: the file is first renamed onto a private empty
//!   file made for it, which the kernel refuses for a directory and which
//!   only one of two concurrent movers can win; it is then linked to the
//!   destination. A destination taken meanwhile leaves the file under its
//!   private name for the caller to put back. Where the file cannot be
//!   linked the move is refused before anything is touched.
//! - Moving a directory: a directory cannot be linked, so this is a check and
//!   a plain rename under one process-wide lock. The kernel refuses a
//!   directory renamed onto a file or a non-empty directory, so no file is
//!   ever replaced. Two limits remain, open to any writer acting inside the
//!   window other than another such move in this process, which is all the
//!   lock serializes, so to another operation of chan too: an empty
//!   directory it makes at the destination is replaced, and a source it
//!   swaps for a symlink to a directory may be followed on a platform that
//!   resolves `name/` through the link. The lock spans every root because a
//!   `Workspace` and a `MiniWorkspace` can cover the same directory.
//! - Moving into a name only the caller owns ([`move_owned`]), a file or a
//!   directory: the same check and plain rename under the same lock. No
//!   other writer makes such a name, and nothing is taken to a private name
//!   on the way, so a crash leaves the entry at one of the two names the
//!   caller recorded.
//!
//! # Case-only renames
//!
//! On a case-insensitive filesystem a case-only rename (`readme.md` to
//! `README.md`) names an existing entry, the source itself. It never reaches
//! this module: the callers that allow one find the source under the new
//! spelling first and keep the plain rename it means. Whether an arm here
//! would refuse it differs by platform and is not relied on.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;

use crate::file_identity;
use crate::file_identity::{FileId, NodeId};

/// Run the test hook registered at a point of an operation, if any. Expands
/// to `Ok(())` outside tests.
macro_rules! hook {
    ($point:ident) => {{
        #[cfg(test)]
        {
            $crate::no_replace::hooks::fire($crate::no_replace::hooks::Point::$point)
        }
        #[cfg(not(test))]
        {
            Ok::<(), std::io::Error>(())
        }
    }};
}

#[cfg(unix)]
mod fallback;
mod install;

pub(crate) use install::{scan, Manifest, Placed};

/// An entry this process made under a reserved name no other writer knows: a
/// temporary file from an exclusive create, or a stage directory from an
/// exclusive `mkdir`, and what was written inside one. Building this value is
/// the caller's statement that the name is such an entry; a path another
/// writer could be replacing must go to [`move_entry`] instead.
pub(crate) struct PrivateStage<'a> {
    rel: &'a Path,
    /// The file the stage's maker holds, when it still had the handle: a
    /// stage name that is no longer that file is refused.
    made: Option<NodeId>,
    /// The file as its maker last read it, every mark included, when the
    /// maker sealed the stage ahead of its publication: a stage file changed
    /// in any mark since is refused.
    sealed: Option<FileId>,
    known_file: bool,
}

impl<'a> PrivateStage<'a> {
    /// The stage at `rel`, a file or a directory, read where it is.
    pub(crate) fn claimed(rel: &'a Path) -> Self {
        Self {
            rel,
            made: None,
            sealed: None,
            known_file: false,
        }
    }

    /// The stage file at `rel` that the open handle `file` created, which is
    /// what the stage is from here on, read from the handle itself.
    pub(crate) fn created_as(rel: &'a Path, file: &cap_std::fs::File) -> io::Result<Self> {
        Ok(Self {
            rel,
            made: Some(file_identity::node_of(file)?),
            sealed: None,
            known_file: true,
        })
    }

    /// The stage file at `rel` that its maker sealed as `file`.
    fn sealed_as(rel: &'a Path, file: FileId) -> Self {
        Self {
            rel,
            made: Some(file.node()),
            sealed: Some(file),
            known_file: true,
        }
    }
}

/// Give the private `stage` the name `to`, both relative to `dir`, failing
/// with `ErrorKind::AlreadyExists` when `to` exists. On success the stage
/// name is gone: the entry has the new name, or a directory published without
/// the native call was installed child by child and its stage removed. On
/// failure the stage is left for its owner to remove. A file copied into a
/// destination this call created, which another writer replaced, wrote or
/// removed before the copy was proved, is [`was_lost_after_create`]: bytes
/// were exposed at the name, so it is not a taken name.
pub(crate) fn publish(dir: &Dir, stage: PrivateStage<'_>, to: &Path) -> io::Result<()> {
    publish_as(dir, &stage, dir, to, false, FileArms::All).map(drop)
}

/// [`publish`] for a file stage whose name must show nothing or the whole
/// file, never a part of it: the native call, or a hard link and an unlink
/// of the stage name, and never the copy into an exclusively created file.
/// Where the filesystem has neither, nothing is made at `to`, the stage is
/// left for its owner, and the error is [`has_no_whole_arm`].
pub(crate) fn publish_whole(dir: &Dir, stage: PrivateStage<'_>, to: &Path) -> io::Result<()> {
    publish_as(dir, &stage, dir, to, false, FileArms::Whole).map(drop)
}

/// Which arms a file publication may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileArms {
    /// Every arm, the copy into an exclusively created file last.
    All,
    /// The native call and the hard link, which show the whole file at once.
    Whole,
    /// The native call alone: one rename, or nothing.
    Native,
}

/// [`publish`], answering what it exposed so that a caller publishing several
/// entries as one operation can take the earlier ones back
/// ([`Placed::withdraw`]) when a later one fails, or when what it published
/// could not be made durable.
pub(crate) fn publish_tracked(dir: &Dir, stage: PrivateStage<'_>, to: &Path) -> io::Result<Placed> {
    publish_as(dir, &stage, dir, to, true, FileArms::All)
}

/// [`publish_tracked`] with the stage under one handle and the destination
/// under another, both on one filesystem: `stage` is relative to
/// `stage_dir`, and `to` and the receipt are relative to `to_dir`.
pub(crate) fn publish_tracked_into(
    stage_dir: &Dir,
    stage: PrivateStage<'_>,
    to_dir: &Dir,
    to: &Path,
) -> io::Result<Placed> {
    publish_as(stage_dir, &stage, to_dir, to, true, FileArms::All)
}

fn publish_as(
    stage_dir: &Dir,
    stage: &PrivateStage<'_>,
    to_base: &Dir,
    to: &Path,
    track: bool,
    arms: FileArms,
) -> io::Result<Placed> {
    let (from_parent, from_leaf) = split(stage_dir, stage.rel)?;
    let (to_parent, to_leaf) = split(to_base, to)?;
    let from_dir = from_parent.as_ref().unwrap_or(stage_dir);
    let to_dir = to_parent.as_ref().unwrap_or(to_base);
    let ends = Ends {
        from_dir,
        from_leaf,
        to_dir,
        to_leaf,
    };
    if stage.known_file {
        return publish_file(&ends, stage, to, track, arms);
    }
    let kind = from_dir.symlink_metadata(from_leaf)?.file_type();
    if kind.is_dir() {
        publish_dir(stage_dir, &ends, stage.rel, to_base, to, track)
    } else if kind.is_file() {
        publish_file(&ends, stage, to, track, arms)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "staged entry is neither a file nor a directory: {}",
                stage.rel.display()
            ),
        ))
    }
}

fn publish_file(
    ends: &Ends<'_>,
    stage: &PrivateStage<'_>,
    to: &Path,
    track: bool,
    arms: FileArms,
) -> io::Result<Placed> {
    // What the stage is comes from this one look, taken before the entry is
    // exposed: afterwards another writer may have put something else at the
    // stage name, and what is there is then no longer this call's. A stage
    // whose maker gave its file must still be that file.
    let not_the_stage = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "staged file is no longer the file its writer made: {}",
                stage.rel.display()
            ),
        )
    };
    let staged =
        file_identity::file_at(ends.from_dir, ends.from_leaf)?.ok_or_else(not_the_stage)?;
    if stage.made.is_some_and(|made| made != staged.node())
        || stage.sealed.is_some_and(|sealed| sealed != staged)
    {
        return Err(not_the_stage());
    }
    hook!(Publish)?;
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    let _copy_fault = copy_arm_faults::claim(ends.to_dir);
    match native_arm(ends) {
        Native::Done(result) => result?,
        Native::Unsupported => {
            if arms == FileArms::Native {
                return Err(no_native_arm(ends.to_leaf));
            }
            #[cfg(unix)]
            {
                if arms == FileArms::Whole {
                    fallback::publish_file_linked(ends, staged.node())?;
                } else if let Some(copy) = fallback::publish_file(ends, staged.node(), true, track)?
                {
                    return Ok(if track {
                        Placed::file(to, copy)
                    } else {
                        Placed::nothing()
                    });
                }
            }
            #[cfg(not(unix))]
            {
                let _ = arms;
                return Err(no_arm());
            }
        }
    }
    Ok(if track {
        Placed::placed_file(ends.to_dir, ends.to_leaf, to, &staged)
    } else {
        Placed::nothing()
    })
}

fn publish_dir(
    stage_dir: &Dir,
    ends: &Ends<'_>,
    stage: &Path,
    to_base: &Dir,
    to: &Path,
    track: bool,
) -> io::Result<Placed> {
    let manifest = if track {
        Some(install::scan(ends.from_dir, ends.from_leaf)?)
    } else {
        None
    };
    hook!(Publish)?;
    match native_arm(ends) {
        Native::Done(result) => {
            result?;
            Ok(manifest.map_or_else(Placed::nothing, |manifest| {
                manifest.placed_whole(ends.to_dir, ends.to_leaf, to)
            }))
        }
        Native::Unsupported => {
            #[cfg(unix)]
            {
                let manifest = match manifest {
                    Some(manifest) => manifest,
                    None => install::scan(ends.from_dir, ends.from_leaf)?,
                };
                install::install(stage_dir, ends, stage, &manifest, to_base, to)
            }
            #[cfg(not(unix))]
            {
                let _ = (stage_dir, stage, manifest, to_base);
                Err(no_arm())
            }
        }
    }
}

/// A private stage as its maker read it once, ahead of its publication: a
/// file with every mark it had, or a directory with everything below it
/// ([`scan`]). A publication from a seal reads the stage no further than its
/// own top, so a directory published by the native call costs the same
/// whatever it holds, and what it placed is still checked entry by entry
/// against the seal when its receipt is settled.
#[derive(Debug)]
pub(crate) enum Seal {
    File(FileId),
    Dir(Manifest),
}

/// Seal the private stage `leaf` of `parent`, a regular file or a directory
/// of regular files and directories.
pub(crate) fn seal(parent: &Dir, leaf: &OsStr) -> io::Result<Seal> {
    match file_identity::file_at(parent, leaf)? {
        Some(file) => Ok(Seal::File(file)),
        None => install::scan(parent, leaf).map(Seal::Dir),
    }
}

/// What [`publish_sealed`] did.
#[derive(Debug)]
pub(crate) enum SealedPublication {
    /// The stage has its name, and this is what was exposed.
    Placed(Placed),
    /// The platform or the filesystem has no no-replace rename, and the
    /// publication was asked for nothing else: nothing was made at the
    /// destination, the stage is as it was, and its seal comes back.
    NoNativeArm(Seal),
}

/// [`publish_tracked_into`] for a stage sealed ahead of the publication:
/// `stage` is relative to `stage_dir`, `to` and the receipt to `to_base`,
/// and `seal` is what [`seal`] read of the stage. A sealed file that changed
/// in any mark since is refused before anything is exposed. With
/// `native_only` the publication is the native call or nothing
/// ([`SealedPublication::NoNativeArm`]), so it never grows with the stage;
/// without it a missing native call takes the fallback, as
/// [`publish_tracked_into`] does. On an error the seal is gone with it: a
/// stage whose publication failed may have lost entries and is only good for
/// its owner to remove.
pub(crate) fn publish_sealed(
    stage_dir: &Dir,
    stage: &Path,
    seal: Seal,
    to_base: &Dir,
    to: &Path,
    native_only: bool,
) -> io::Result<SealedPublication> {
    let (from_parent, from_leaf) = split(stage_dir, stage)?;
    let (to_parent, to_leaf) = split(to_base, to)?;
    let ends = Ends {
        from_dir: from_parent.as_ref().unwrap_or(stage_dir),
        from_leaf,
        to_dir: to_parent.as_ref().unwrap_or(to_base),
        to_leaf,
    };
    match seal {
        Seal::File(file) => {
            let arms = if native_only {
                FileArms::Native
            } else {
                FileArms::All
            };
            match publish_file(&ends, &PrivateStage::sealed_as(stage, file), to, true, arms) {
                Ok(placed) => Ok(SealedPublication::Placed(placed)),
                Err(error) if has_no_native_arm(&error) => {
                    Ok(SealedPublication::NoNativeArm(Seal::File(file)))
                }
                Err(error) => Err(error),
            }
        }
        Seal::Dir(manifest) => {
            hook!(Publish)?;
            match native_arm(&ends) {
                Native::Done(result) => {
                    result?;
                    Ok(SealedPublication::Placed(manifest.placed_whole(
                        ends.to_dir,
                        ends.to_leaf,
                        to,
                    )))
                }
                Native::Unsupported if native_only => {
                    Ok(SealedPublication::NoNativeArm(Seal::Dir(manifest)))
                }
                Native::Unsupported => {
                    #[cfg(unix)]
                    {
                        install::install(stage_dir, &ends, stage, &manifest, to_base, to)
                            .map(SealedPublication::Placed)
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = manifest;
                        Err(no_arm())
                    }
                }
            }
        }
    }
}

/// Give the entry under the private name `hidden` the name `to`, keeping its
/// inode: the native arm, or a link and an unlink. It is never copied, since
/// a program holding the entry open keeps writing that inode. A taken `to` is
/// `ErrorKind::AlreadyExists` and the entry stays under `hidden`; so does a
/// filesystem with neither arm, as `ErrorKind::Unsupported`. A symlink the
/// filesystem will not link is made again at `to` from its target, which is
/// all a symlink is.
pub(crate) fn publish_inode(dir: &Dir, hidden: &Path, to: &Path) -> io::Result<()> {
    let (from_parent, from_leaf) = split(dir, hidden)?;
    let (to_parent, to_leaf) = split(dir, to)?;
    publish_inode_at(&Ends {
        from_dir: from_parent.as_ref().unwrap_or(dir),
        from_leaf,
        to_dir: to_parent.as_ref().unwrap_or(dir),
        to_leaf,
    })
}

fn publish_inode_at(ends: &Ends<'_>) -> io::Result<()> {
    match native_arm(ends) {
        Native::Done(result) => result,
        Native::Unsupported => {
            #[cfg(unix)]
            {
                fallback::publish_inode(ends)
            }
            #[cfg(not(unix))]
            {
                Err(no_arm())
            }
        }
    }
}

/// Why [`move_entry`] or [`move_aside`] did not do what it was asked.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// The error of the call that stopped it. `ErrorKind::AlreadyExists` is a
    /// taken destination and `ErrorKind::CrossesDevices` a destination on
    /// another filesystem.
    Io(io::Error),
    /// The filesystem has neither a rename that refuses an existing
    /// destination nor hard links, so the entry cannot be moved without the
    /// risk of replacing or losing a file.
    #[cfg_attr(not(unix), allow(dead_code, reason = "only the fallback refuses"))]
    Unsupported,
    /// The source is not a regular file or a directory.
    #[cfg_attr(not(unix), allow(dead_code, reason = "only the fallback looks"))]
    Special,
}

impl Refusal {
    /// The refusal as one `io::Error`: the error itself, else
    /// `ErrorKind::Unsupported` for a filesystem with neither arm, or
    /// `ErrorKind::InvalidInput` for a source that is not a regular file or a
    /// directory.
    pub(crate) fn into_io(self) -> io::Error {
        match self {
            Self::Io(error) => error,
            Self::Unsupported => io::Error::new(
                io::ErrorKind::Unsupported,
                "this filesystem has neither a no-replace rename nor hard links",
            ),
            Self::Special => io::Error::new(
                io::ErrorKind::InvalidInput,
                "the source is not a regular file or a directory",
            ),
        }
    }
}

/// A move that did not complete.
#[derive(Debug)]
pub(crate) struct MoveError {
    pub(crate) refusal: Refusal,
    /// Where the source is when it is no longer under its own name: the
    /// private name, relative to the root handle, it was taken to before the
    /// move stopped. The caller puts it back with [`publish_inode`]. `None`
    /// means the source was not touched.
    pub(crate) detached: Option<PathBuf>,
}

impl MoveError {
    fn untouched(error: io::Error) -> Self {
        Self {
            refusal: Refusal::Io(error),
            detached: None,
        }
    }
}

/// Rename the live entry `from` to `to`, both relative to `dir`, refusing a
/// `to` that exists. The entry itself is moved: a file another program has
/// open keeps being that program's file under the new name.
pub(crate) fn move_entry(dir: &Dir, from: &Path, to: &Path) -> Result<(), MoveError> {
    move_between(dir, from, dir, to)
}

/// [`move_entry`] between two directory handles: the live entry `from`,
/// relative to `from_dir`, renamed to `to`, relative to `to_dir`, refusing a
/// `to` that exists, by the same arms. Both handles must be on one
/// filesystem: otherwise the native call, and the fallback's link probe for
/// a file or its rename for a directory, answer `ErrorKind::CrossesDevices`
/// with the source untouched. A file the fallback left under a private name
/// is named in [`MoveError::detached`] relative to `from_dir`.
pub(crate) fn move_between(
    from_dir: &Dir,
    from: &Path,
    to_dir: &Dir,
    to: &Path,
) -> Result<(), MoveError> {
    let (from_parent, from_leaf) = split(from_dir, from).map_err(MoveError::untouched)?;
    let (to_parent, to_leaf) = split(to_dir, to).map_err(MoveError::untouched)?;
    let ends = Ends {
        from_dir: from_parent.as_ref().unwrap_or(from_dir),
        from_leaf,
        to_dir: to_parent.as_ref().unwrap_or(to_dir),
        to_leaf,
    };
    match native_arm(&ends) {
        Native::Done(result) => result.map_err(MoveError::untouched),
        Native::Unsupported => {
            #[cfg(unix)]
            {
                fallback::move_entry(&ends).map_err(|error| in_folder(error, from))
            }
            #[cfg(not(unix))]
            {
                Err(MoveError::untouched(no_arm()))
            }
        }
    }
}

/// Rename the entry `from`, relative to `from_dir`, to `to`, relative to
/// `to_dir`, where `to` is a name only the caller owns: one no other writer
/// knows or makes, as a trash entry's `payload` or `probe` or a removal's
/// own hidden name beside its source. The native call refuses an existing
/// `to` as [`move_between`]'s does. Without it, this is a look that finds
/// `to` absent and a plain rename, under the lock the fallback's directory
/// moves hold, so two such moves in this process never both find it free;
/// unlike [`move_between`]'s fallback for a file, no arm takes the entry to
/// a private name on the way, so an interrupted move leaves it at `from` or
/// at `to`, where whoever owns `to` knows to look. The entry moved is
/// whatever has `from`'s name at the rename, of any kind: the caller judges
/// what arrived. Both handles must be on one filesystem: otherwise the
/// answer is `ErrorKind::CrossesDevices` with the entry untouched.
pub(crate) fn move_owned(from_dir: &Dir, from: &Path, to_dir: &Dir, to: &Path) -> io::Result<()> {
    let (from_parent, from_leaf) = split(from_dir, from)?;
    let (to_parent, to_leaf) = split(to_dir, to)?;
    let ends = Ends {
        from_dir: from_parent.as_ref().unwrap_or(from_dir),
        from_leaf,
        to_dir: to_parent.as_ref().unwrap_or(to_dir),
        to_leaf,
    };
    match native_arm(&ends) {
        Native::Done(result) => result,
        Native::Unsupported => {
            #[cfg(unix)]
            {
                fallback::move_owned(&ends)
            }
            #[cfg(not(unix))]
            {
                Err(no_arm())
            }
        }
    }
}

/// Give the entry `from`, relative to `from_dir`, the visible name `to`,
/// relative to `to_dir`, where `from` is a name only the caller owns (a
/// removal's hidden name, the private name it takes an entry aside to, a
/// trash entry's `payload`) and `to` is a name any program can take. An
/// existing `to` is refused with `ErrorKind::AlreadyExists` and the entry
/// left at `from`. The native call does it in one rename. Without it:
///
/// - a file, or any other entry that is not a directory, is linked to `to`,
///   which refuses an existing name as one call, and then `from` is
///   removed. It passes under no private name, so a process that dies
///   between the two leaves it under both names, and whoever owns `from`
///   finds it there again and removes that name
///   (`rooted_fs::move_to_free_name` does);
/// - where the filesystem has no hard links, or none for a symlink, a FIFO
///   or a socket, the entry goes by a look that finds `to` free and a plain
///   rename, under the lock the fallback's directory moves hold. An entry
///   another program makes at `to` between the two is replaced where
///   `rename(2)` replaces one; nothing better is left on such a filesystem,
///   and refusing the move would keep the entry hidden at every later try;
/// - a link refused for any other reason is the answer, and the entry stays
///   at `from`: the caller keeps what makes the next open try again;
/// - a directory goes as [`move_between`] moves one, by its look and its
///   rename under that lock.
///
/// Both handles must be on one filesystem.
pub(crate) fn move_to_visible(
    from_dir: &Dir,
    from: &Path,
    to_dir: &Dir,
    to: &Path,
) -> io::Result<()> {
    let (from_parent, from_leaf) = split(from_dir, from)?;
    let (to_parent, to_leaf) = split(to_dir, to)?;
    let ends = Ends {
        from_dir: from_parent.as_ref().unwrap_or(from_dir),
        from_leaf,
        to_dir: to_parent.as_ref().unwrap_or(to_dir),
        to_leaf,
    };
    match native_arm(&ends) {
        Native::Done(result) => result,
        Native::Unsupported => {
            #[cfg(unix)]
            {
                fallback::move_to_visible(&ends)
            }
            #[cfg(not(unix))]
            {
                Err(no_arm())
            }
        }
    }
}

/// Take the live regular file `from` to a fresh private name in its own
/// folder and answer that name, relative to `dir`. Nothing lists, copies or
/// indexes it there; [`publish_inode`] gives it a name again.
pub(crate) fn move_aside(dir: &Dir, from: &Path) -> Result<PathBuf, MoveError> {
    let (from_parent, from_leaf) = split(dir, from).map_err(MoveError::untouched)?;
    let from_dir = from_parent.as_ref().unwrap_or(dir);
    let folder = from.parent().unwrap_or(Path::new(""));
    let native = crate::fs_ops::with_fresh_name(|name| {
        match native_arm(&Ends {
            from_dir,
            from_leaf,
            to_dir: from_dir,
            to_leaf: OsStr::new(name),
        }) {
            Native::Done(result) => result.map(|()| true),
            Native::Unsupported => Ok(false),
        }
    });
    match native {
        Ok((true, name)) => Ok(folder.join(name)),
        Ok((false, _)) => {
            #[cfg(unix)]
            {
                fallback::detach(from_dir, from_leaf, from_dir)
                    .map(|hidden| folder.join(hidden))
                    .map_err(|error| in_folder(error, from))
            }
            #[cfg(not(unix))]
            {
                Err(MoveError::untouched(no_arm()))
            }
        }
        Err(error) => Err(MoveError::untouched(error)),
    }
}

/// Name a detached entry relative to the root handle: the fallback knows it
/// by its leaf in the source's folder.
#[cfg(unix)]
fn in_folder(mut error: MoveError, from: &Path) -> MoveError {
    let folder = from.parent().unwrap_or(Path::new(""));
    error.detached = error.detached.map(|leaf| folder.join(leaf));
    error
}

/// Rename the entry `from_leaf` in `from_dir` to `to_leaf` in `to_dir` by
/// the platform's rename that refuses an existing destination, and by no
/// other arm. `Ok(true)`: the rename was made. `Ok(false)`: the platform
/// or this filesystem has no such rename, and nothing was done. `Err`: the
/// call's own error, `ErrorKind::AlreadyExists` for a taken destination.
/// The entry renamed is whatever has the source's name at the call, of any
/// kind: the caller judges what arrived. Nothing is synced.
pub(crate) fn rename_native(
    from_dir: &Dir,
    from_leaf: &OsStr,
    to_dir: &Dir,
    to_leaf: &OsStr,
) -> io::Result<bool> {
    let ends = Ends {
        from_dir,
        from_leaf,
        to_dir,
        to_leaf,
    };
    match native_arm(&ends) {
        Native::Done(result) => result.map(|()| true),
        Native::Unsupported => Ok(false),
    }
}

/// Move the directory `from_leaf` in `from_dir` to `to_leaf` in `to_dir`,
/// refusing a `to_leaf` that exists: the platform's rename that refuses an
/// existing destination, or on Unix without it the fallback's directory
/// move alone, a look that requires a directory at the source and nothing
/// at the destination and then a plain rename under the fallback's lock,
/// with the limits the module text gives it. No arm takes any entry to a
/// private name: an entry at the source's name that is not a directory is
/// refused by the fallback (`ErrorKind::NotADirectory`) and moved whole by
/// the platform's call, where the caller judges what arrived. Off Unix,
/// without the platform's call, the answer is `ErrorKind::Unsupported`.
/// Nothing is synced.
pub(crate) fn move_dir_between(
    from_dir: &Dir,
    from_leaf: &OsStr,
    to_dir: &Dir,
    to_leaf: &OsStr,
) -> io::Result<()> {
    let ends = Ends {
        from_dir,
        from_leaf,
        to_dir,
        to_leaf,
    };
    match native_arm(&ends) {
        Native::Done(result) => result,
        Native::Unsupported => {
            #[cfg(unix)]
            {
                fallback::move_dir(&ends)
            }
            #[cfg(not(unix))]
            {
                Err(no_arm())
            }
        }
    }
}

/// [`publish_inode`] from `from_leaf` in `from_dir` to `to_leaf` in
/// `to_dir`, two directories the caller opened: the entry keeps its inode,
/// by the native arm or a link and an unlink. A taken `to_leaf` is
/// `ErrorKind::AlreadyExists` and the entry stays at `from_leaf`; so does a
/// filesystem with neither arm, as `ErrorKind::Unsupported`. `Ok` is also
/// the answer where the link was made and the unlink of `from_leaf` failed,
/// which leaves the entry at both names: a caller that must know looks at
/// `from_leaf` again. Nothing is synced.
pub(crate) fn publish_inode_between(
    from_dir: &Dir,
    from_leaf: &OsStr,
    to_dir: &Dir,
    to_leaf: &OsStr,
) -> io::Result<()> {
    publish_inode_at(&Ends {
        from_dir,
        from_leaf,
        to_dir,
        to_leaf,
    })
}

/// How far [`detach_planned`] has come when it calls back.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum Detaching {
    /// The source is linked to the probe name, and still has its own: the
    /// caller unlinks the probe name here.
    ProbeLinked,
    /// The caller has unlinked the probe name, and the rename is next.
    ProbeRemoved,
    /// The source was renamed onto the hidden name.
    Detached,
}

/// Take the regular file `from_leaf` in `from_dir` to the name `hidden` in
/// that folder, by the steps [`move_aside`]'s fallback takes, with both
/// private names given by the caller and nothing claimed or cleaned up:
/// the file is linked to `probe` in `link_dir`; `between` is called with
/// [`Detaching::ProbeLinked`], where the caller unlinks `probe` by its own
/// look, and then with [`Detaching::ProbeRemoved`]; the file is renamed
/// onto `hidden`, which replaces a file that has that name, and `between`
/// is called with [`Detaching::Detached`]. An error `between` answers
/// stops the call there, with nothing undone. Nothing is looked at:
/// whether `probe` and `hidden` hold what they should is the caller's to
/// ask, in `between`. Nothing is synced, and nothing is unlinked here.
///
/// A link the filesystem cannot make is [`Refusal::Unsupported`], or an
/// error where the source is no longer a regular file; every other failure
/// is the error of the call that failed. [`MoveError::detached`] names
/// `hidden` where the rename was made, which is only where `between`
/// refused after it.
#[cfg(unix)]
pub(crate) fn detach_planned(
    from_dir: &Dir,
    from_leaf: &OsStr,
    link_dir: &Dir,
    hidden: &OsStr,
    probe: &OsStr,
    between: &mut dyn FnMut(Detaching) -> io::Result<()>,
) -> Result<(), MoveError> {
    fallback::detach_planned(from_dir, from_leaf, link_dir, hidden, probe, between)
}

/// Link the entry `from_leaf` in `from_dir` to `to_leaf` in `to_dir` by a
/// call that refuses an existing name, and unlink nothing: the entry has
/// both names when this returns `Ok`. A taken `to_leaf` is
/// `ErrorKind::AlreadyExists`, also where the filesystem answers it as a
/// refused permission.
#[cfg(unix)]
pub(crate) fn link_private(
    from_dir: &Dir,
    from_leaf: &OsStr,
    to_dir: &Dir,
    to_leaf: &OsStr,
) -> io::Result<()> {
    fallback::link_planned(&Ends {
        from_dir,
        from_leaf,
        to_dir,
        to_leaf,
    })
}

/// Sync the directory `dir`, so that the names a publication made in it
/// survive a crash.
pub(crate) fn sync_dir(dir: &Dir) -> io::Result<()> {
    #[cfg(test)]
    hooks::syncing(dir)?;
    crate::fs_ops::sync_dir_handle(dir).map_err(|error| io::Error::other(error.to_string()))
}

/// The error for an entry a publication placed that is no longer where it
/// was placed, at `path`: another writer moved, replaced or changed it, or
/// the directory that holds it, before the publication was final.
pub(crate) fn moved(path: PathBuf) -> io::Error {
    io::Error::other(install::Moved(path))
}

/// Whether `error` is a [`moved`] one.
pub(crate) fn was_moved(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<install::Moved>())
}

/// How a destination a publication created and wrote stopped being its own.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix copy arm loses one")
)]
enum Loss {
    /// Another entry has the name.
    Replaced,
    /// The file has another length or other bytes than were written.
    Written,
    /// Nothing has the name.
    Removed,
}

/// The error payload of [`lost_after_create`].
#[derive(Debug)]
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix copy arm loses one")
)]
struct LostAfterCreate {
    leaf: PathBuf,
    loss: Loss,
}

impl std::fmt::Display for LostAfterCreate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let how = match self.loss {
            Loss::Replaced => "was replaced",
            Loss::Written => "was written by another writer",
            Loss::Removed => "was removed",
        };
        write!(
            f,
            "destination {how} after this publication created and wrote it: {}",
            self.leaf.display()
        )
    }
}

impl std::error::Error for LostAfterCreate {}

/// The error for a destination `leaf` that a publication created by an
/// exclusive create and wrote, and that was no longer its own when it was
/// proved: replaced, written by another writer, or removed, as `loss` says.
/// The name was free when it was created and bytes were exposed there, so
/// this is never `ErrorKind::AlreadyExists`, which callers read as a taken
/// name and nothing published, nor `ErrorKind::NotFound`.
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix copy arm loses one")
)]
fn lost_after_create(leaf: &OsStr, loss: Loss) -> io::Error {
    io::Error::other(LostAfterCreate {
        leaf: PathBuf::from(leaf),
        loss,
    })
}

/// Whether `error` is a [`lost_after_create`] one.
pub(crate) fn was_lost_after_create(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<LostAfterCreate>())
}

/// The error payload of [`no_whole_arm`].
#[derive(Debug)]
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix fallback lacks a whole arm")
)]
struct NoWholeArm(PathBuf);

impl std::fmt::Display for NoWholeArm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this filesystem has neither a no-replace rename nor hard links, so {} cannot be \
             published whole; nothing was made at the name",
            self.0.display()
        )
    }
}

impl std::error::Error for NoWholeArm {}

/// The error for a file [`publish_whole`] could not publish at `leaf`: the
/// filesystem has neither the native call nor hard links, and nothing was
/// made at the name. Its kind is `ErrorKind::Unsupported`.
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the Unix fallback lacks a whole arm")
)]
fn no_whole_arm(leaf: &OsStr) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, NoWholeArm(PathBuf::from(leaf)))
}

/// Whether `error` is a [`no_whole_arm`] one.
pub(crate) fn has_no_whole_arm(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<NoWholeArm>())
}

/// The error payload of [`no_native_arm`].
#[derive(Debug)]
struct NoNativeArm(PathBuf);

impl std::fmt::Display for NoNativeArm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this platform or filesystem has no no-replace rename, so {} was not published by \
             one; nothing was made at the name",
            self.0.display()
        )
    }
}

impl std::error::Error for NoNativeArm {}

/// The error for a file a native-only publication could not place at
/// `leaf`: the native call is unavailable, and nothing was made at the
/// name. Its kind is `ErrorKind::Unsupported`.
fn no_native_arm(leaf: &OsStr) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, NoNativeArm(PathBuf::from(leaf)))
}

/// Whether `error` is a [`no_native_arm`] one.
fn has_no_native_arm(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<NoNativeArm>())
}

/// The child a directory publication found taken, when it was not the
/// destination itself: `error` is then `ErrorKind::AlreadyExists` for a name
/// inside the directory being installed.
pub(crate) fn taken_child(error: &io::Error) -> Option<&Path> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<install::TakenChild>())
        .map(|taken| taken.0.as_path())
}

#[cfg(not(unix))]
fn no_arm() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "no rename that refuses an existing destination on this platform or filesystem",
    )
}

/// The two leaf names of one operation, each in its opened parent.
struct Ends<'a> {
    from_dir: &'a Dir,
    from_leaf: &'a OsStr,
    to_dir: &'a Dir,
    to_leaf: &'a OsStr,
}

enum Native {
    #[cfg_attr(
        not(any(
            target_os = "linux",
            target_os = "android",
            target_vendor = "apple",
            windows
        )),
        allow(dead_code, reason = "no native no-replace rename is wired here")
    )]
    Done(io::Result<()>),
    /// The platform or this filesystem has no no-replace rename.
    #[cfg_attr(windows, allow(dead_code, reason = "MoveFileExW always refuses"))]
    Unsupported,
}

fn native_arm(ends: &Ends<'_>) -> Native {
    #[cfg(all(test, unix))]
    if hooks::forced() != hooks::Arm::Native {
        return Native::Unsupported;
    }
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    if copy_arm_faults::active() || native_off::active() {
        return Native::Unsupported;
    }
    let native = native(ends);
    #[cfg(test)]
    hooks::note_native(matches!(native, Native::Done(_)));
    native
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn native(ends: &Ends<'_>) -> Native {
    use rustix::fs::{renameat_with, RenameFlags};

    // Each parent was resolved through the capability handle, as cap-std's
    // own rename does, so only the leaf names reach the syscall and no path
    // component outside the sandbox is ever walked by the kernel.
    match renameat_with(
        ends.from_dir,
        ends.from_leaf,
        ends.to_dir,
        ends.to_leaf,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Native::Done(Ok(())),
        Err(errno) if fallback::native_unsupported(&fallback::PLATFORM, errno.raw_os_error()) => {
            Native::Unsupported
        }
        Err(errno) => Native::Done(Err(errno.into())),
    }
}

/// Split a validated relative path into its opened parent (`None` for the
/// handle itself) and its leaf name.
fn split<'p>(dir: &Dir, path: &'p Path) -> io::Result<(Option<Dir>, &'p OsStr)> {
    let leaf = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no final name: {}", path.display()),
        )
    })?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Some(dir.open_dir(parent)?),
        _ => None,
    };
    Ok((parent, leaf))
}

#[cfg(windows)]
fn native(ends: &Ends<'_>) -> Native {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    // Each parent was resolved through the capability handle and is named by
    // the final path of that open handle, as cap-std's own Windows rename
    // does. A junction swapped into an intermediate component after the
    // parent is opened is not walked from the root; what remains is the
    // window between reading the handle's path and the move, the same one
    // cap-std has.
    let resolved = (|| {
        let mut from_path = handle_path(ends.from_dir)?;
        from_path.push(ends.from_leaf);
        let mut to_path = handle_path(ends.to_dir)?;
        to_path.push(ends.to_leaf);
        Ok::<_, io::Error>((from_path, to_path))
    })();
    let (from_path, to_path) = match resolved {
        Ok(paths) => paths,
        Err(error) => return Native::Done(Err(error)),
    };
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<u16>>()
    };
    let (from_wide, to_wide) = (wide(&from_path), wide(&to_path));
    // SAFETY: both buffers are NUL-terminated UTF-16 that outlive the call.
    let moved = unsafe { MoveFileExW(from_wide.as_ptr(), to_wide.as_ptr(), 0) };
    if moved != 0 {
        Native::Done(Ok(()))
    } else {
        Native::Done(Err(io::Error::last_os_error()))
    }
}

/// The final path of an open directory handle, in its `\\?\` form, which
/// takes a pushed leaf name as is and has no `MAX_PATH` limit.
#[cfg(windows)]
pub(crate) fn handle_path(dir: &Dir) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED,
    };

    let mut buf = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: the handle stays open for the borrow of `dir`, and `buf`
        // holds `capacity` UTF-16 units.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                dir.as_raw_handle(),
                buf.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // Success returns the length without the NUL; a buffer too small
        // returns the size it needs, NUL included.
        if len < buf.len() {
            buf.truncate(len);
            return Ok(std::ffi::OsString::from_wide(&buf).into());
        }
        buf.resize(len, 0);
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn native(_ends: &Ends<'_>) -> Native {
    Native::Unsupported
}

/// A test's copy-arm fault, for tests outside this crate, which cannot reach
/// the per-thread `hooks`: armed for a folder, the next file publication
/// into that folder takes the copy arm, as on a filesystem with neither the
/// native call nor hard links, and once the copy's bytes are in and synced,
/// before the copy is proved, another writer replaces or removes its
/// destination. A fault is keyed by the folder's device and inode, so it
/// reaches only publications into that folder, from any thread, and the
/// guard `arm` returns removes a fault no publication met. Compiled for this
/// crate's tests and for downstream test builds that enable `test-hooks`.
#[cfg(all(unix, any(test, feature = "test-hooks")))]
#[doc(hidden)]
pub mod copy_arm_faults {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::io;
    use std::path::Path;
    use std::sync::{LazyLock, Mutex, PoisonError};

    use cap_std::fs::Dir;

    /// What the other writer does to the copy's destination.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Interference {
        /// Puts another file, holding [`REPLACEMENT`], at the name.
        Replaced,
        /// Removes the name.
        Removed,
    }

    /// The bytes of the file a [`Interference::Replaced`] fault puts at the
    /// destination.
    pub const REPLACEMENT: &[u8] = b"another writer's file";

    static FAULTS: LazyLock<Mutex<HashMap<(u64, u64), Interference>>> =
        LazyLock::new(Default::default);

    thread_local! {
        /// The fault of the publication running on this thread.
        static ACTIVE: Cell<Option<Interference>> = const { Cell::new(None) };
    }

    /// Removes its fault if no publication met it.
    pub struct FaultGuard((u64, u64));

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Arm `interference` for the next file publication into `folder`.
    pub fn arm(folder: &Path, interference: Interference) -> io::Result<FaultGuard> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(folder)?;
        let key = (meta.dev(), meta.ino());
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, interference);
        Ok(FaultGuard(key))
    }

    /// Clears this thread's active fault when it drops.
    pub(super) struct Active(());

    impl Drop for Active {
        fn drop(&mut self) {
            ACTIVE.with(|active| active.set(None));
        }
    }

    /// Take the fault armed for `dir`, the destination folder of the file
    /// publication about to run on this thread, and make it this thread's
    /// active one until the answered guard drops.
    pub(super) fn claim(dir: &Dir) -> Option<Active> {
        use cap_std::fs::MetadataExt as _;
        let interference = {
            let mut faults = FAULTS.lock().unwrap_or_else(PoisonError::into_inner);
            if faults.is_empty() {
                return None;
            }
            let meta = dir.dir_metadata().ok()?;
            faults.remove(&(meta.dev(), meta.ino()))?
        };
        ACTIVE.with(|active| active.set(Some(interference)));
        Some(Active(()))
    }

    /// Whether the publication on this thread has a fault: it then takes
    /// the copy arm.
    pub(super) fn active() -> bool {
        ACTIVE.with(|active| active.get().is_some())
    }

    /// Act as the other writer on the destination `leaf` in `dir` of the
    /// copy running on this thread, once, if its publication has a fault.
    pub(super) fn interfere(dir: &Dir, leaf: &OsStr) -> io::Result<()> {
        match ACTIVE.with(Cell::take) {
            Some(Interference::Replaced) => {
                let mut theirs = leaf.to_os_string();
                theirs.push(".theirs");
                dir.write(&theirs, REPLACEMENT)?;
                dir.rename(&theirs, dir, leaf)
            }
            Some(Interference::Removed) => dir.remove_file(leaf),
            None => Ok(()),
        }
    }
}

/// A test's stand-in for a filesystem without the native call, for tests
/// outside this crate, which cannot reach the per-thread `hooks`: while the
/// guard [`scope`] answers lives, every operation on its thread takes the
/// fallback. Per thread, so it reaches only the operation that opened it.
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`, on Unix, the only family with a fallback to take.
#[cfg(all(unix, any(test, feature = "test-hooks")))]
pub(crate) mod native_off {
    use std::cell::Cell;

    thread_local! {
        static OFF: Cell<bool> = const { Cell::new(false) };
    }

    /// Ends the scope when it drops.
    pub(crate) struct Scope(());

    impl Drop for Scope {
        fn drop(&mut self) {
            OFF.with(|off| off.set(false));
        }
    }

    #[must_use = "the native call is off until the guard drops"]
    pub(crate) fn scope() -> Scope {
        OFF.with(|off| off.set(true));
        Scope(())
    }

    pub(super) fn active() -> bool {
        OFF.with(Cell::get)
    }
}

/// Test-only controls, all per thread, so parallel tests cannot see each
/// other's settings: which arm runs, and closures that run at named points
/// inside an operation, where another writer's interference is staged.
#[cfg(test)]
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "only the Unix fallback has other arms and windows"
    )
)]
pub(crate) mod hooks {
    use std::cell::{Cell, RefCell};
    use std::io;

    use crate::file_identity::NodeId;

    /// The first arm an operation is allowed to take.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Arm {
        /// The platform's own: the native call where there is one.
        Native,
        /// As on a filesystem without the native call.
        Link,
        /// As on a filesystem without the native call or hard links.
        Copy,
    }

    /// A place inside an operation where a test can act as another writer,
    /// or fail the operation by answering an error.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Point {
        /// Before the call that gives a stage its name.
        Publish,
        /// The copy arm, with the destination created and its identity not
        /// yet read from the created handle. An error answered here is that
        /// read's own answer.
        Created,
        /// The copy arm, with the destination created and nothing written.
        Copy,
        /// The copy arm, with the bytes written and synced and nothing yet
        /// checked about the destination.
        CopySynced,
        /// The copy arm failed, before it looks at the destination again.
        CopyFailed,
        /// Each hard link the fallback makes, before it is made. An error
        /// answered here is the link's own answer.
        Link,
        /// A file publication's link arm, with the stage linked to the
        /// destination and the stage name not yet removed.
        Linked,
        /// A file move, with both ends looked at and nothing touched.
        MoveChecked,
        /// A file move, after the link probe and before the detach.
        MoveProbed,
        /// A file move, with the source under its private name.
        MoveDetached,
        /// A directory move, between its check and its rename.
        DirWindow,
        /// A move to a visible name, with the entry linked there and its
        /// own name not yet removed.
        MoveLinked,
        /// A directory install, before each file is placed.
        InstallFile,
        /// A file just given its name by a rename or a link, before the look
        /// that identifies it as the staged file.
        Placed,
        /// A directory install that failed, before it withdraws.
        InstallFailed,
        /// A withdrawal, between the look at a placed file and taking it.
        WithdrawLooked,
        /// A draft promotion, with everything published and nothing yet
        /// checked or made durable.
        Promoted,
    }

    type Hook = Box<dyn FnOnce() -> io::Result<()>>;

    thread_local! {
        static FORCED: Cell<Arm> = const { Cell::new(Arm::Native) };
        static HOOKS: RefCell<Vec<(Point, Hook)>> = const { RefCell::new(Vec::new()) };
        static NATIVE_RAN: Cell<Option<bool>> = const { Cell::new(None) };
        static FILE_ARM: Cell<Option<Arm>> = const { Cell::new(None) };
        static SYNCS: RefCell<Option<SyncLog>> = const { RefCell::new(None) };
    }

    struct SyncLog {
        synced: Vec<NodeId>,
        fail_at: Option<usize>,
    }

    /// Records the directories synced on this thread while it lives, and
    /// stops recording when it drops.
    pub(crate) struct SyncWatch(());

    impl SyncWatch {
        /// Each directory synced so far, in order, the failed one included.
        pub(crate) fn synced(&self) -> Vec<NodeId> {
            SYNCS.with(|log| {
                log.borrow()
                    .as_ref()
                    .map_or_else(Vec::new, |log| log.synced.clone())
            })
        }
    }

    impl Drop for SyncWatch {
        fn drop(&mut self) {
            SYNCS.with(|log| *log.borrow_mut() = None);
        }
    }

    /// Record every directory [`super::sync_dir`] syncs on this thread from
    /// now on, and fail the `fail_at`-th of them, counted from 0, with an
    /// error instead of syncing it.
    #[must_use = "syncs are recorded until the guard drops"]
    pub(crate) fn watch_syncs(fail_at: Option<usize>) -> SyncWatch {
        SYNCS.with(|log| {
            *log.borrow_mut() = Some(SyncLog {
                synced: Vec::new(),
                fail_at,
            });
        });
        SyncWatch(())
    }

    pub(super) fn syncing(dir: &cap_std::fs::Dir) -> io::Result<()> {
        let node = crate::file_identity::dir_node(dir)?;
        SYNCS.with(|log| match log.borrow_mut().as_mut() {
            Some(log) => {
                log.synced.push(node);
                if log.fail_at == Some(log.synced.len() - 1) {
                    Err(io::Error::other("injected sync failure"))
                } else {
                    Ok(())
                }
            }
            None => Ok(()),
        })
    }

    /// Note whether the platform's native call ran, or the platform or the
    /// filesystem sent the operation to the fallback.
    pub(crate) fn note_native(ran: bool) {
        NATIVE_RAN.with(|cell| cell.set(Some(ran)));
    }

    /// Whether the native call ran in the last operation on this thread that
    /// tried it; reading clears it.
    pub(crate) fn native_ran() -> Option<bool> {
        NATIVE_RAN.with(Cell::take)
    }

    /// Note the fallback arm that placed a file: [`Arm::Link`] or
    /// [`Arm::Copy`].
    pub(crate) fn note_file_arm(arm: Arm) {
        FILE_ARM.with(|cell| cell.set(Some(arm)));
    }

    /// The fallback arm that last placed a file on this thread, if one did;
    /// reading clears it.
    pub(crate) fn file_arm() -> Option<Arm> {
        FILE_ARM.with(Cell::take)
    }

    /// Restores the platform's arm and drops unfired hooks when it drops, so
    /// a failed test does not leak its settings to the next test on the
    /// thread.
    pub(crate) struct Forced(());

    impl Drop for Forced {
        fn drop(&mut self) {
            FORCED.with(|arm| arm.set(Arm::Native));
            HOOKS.with(|hooks| hooks.borrow_mut().clear());
        }
    }

    #[must_use = "the arm is forced until the guard drops"]
    pub(crate) fn force(arm: Arm) -> Forced {
        FORCED.with(|forced| forced.set(arm));
        Forced(())
    }

    pub(crate) fn forced() -> Arm {
        FORCED.with(Cell::get)
    }

    /// Run `hook` once, the next time this thread reaches `point`. Hooks set
    /// for one point run in the order they were set, one per visit.
    pub(crate) fn at(point: Point, hook: impl FnOnce() -> io::Result<()> + 'static) {
        HOOKS.with(|hooks| hooks.borrow_mut().push((point, Box::new(hook))));
    }

    pub(crate) fn fire(point: Point) -> io::Result<()> {
        let hook = HOOKS.with(|hooks| {
            let mut hooks = hooks.borrow_mut();
            let index = hooks.iter().position(|(at, _)| *at == point)?;
            Some(hooks.remove(index).1)
        });
        match hook {
            Some(hook) => hook(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;

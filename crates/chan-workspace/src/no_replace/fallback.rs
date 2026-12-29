//! The arms that run where the platform or the filesystem has no rename that
//! refuses an existing destination. Unix only: Windows always has the native
//! call.

use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::{Mutex, PoisonError};

use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt as _};

use super::{lost_after_create, Detaching, Ends, Loss, MoveError, Refusal};
use crate::file_identity::{self, FileId, NodeId};
use crate::fs_ops::{claim_hidden, with_fresh_name};

/// The errno values the classifiers below read, as one platform numbers
/// them. A table rather than the constants themselves, so that a test on one
/// platform can feed the classifiers another platform's numbers: Linux gives
/// `ENOTSUP` and `EOPNOTSUPP` one value and Darwin gives them two, and a
/// classifier that forgot one of them is only wrong on Darwin.
pub(super) struct Errnos {
    pub(super) inval: i32,
    pub(super) nosys: i32,
    pub(super) notsup: i32,
    pub(super) opnotsupp: i32,
    pub(super) perm: i32,
}

pub(super) const PLATFORM: Errnos = Errnos {
    inval: libc::EINVAL,
    nosys: libc::ENOSYS,
    notsup: libc::ENOTSUP,
    opnotsupp: libc::EOPNOTSUPP,
    perm: libc::EPERM,
};

/// Whether the native rename's errno means "this kernel or filesystem cannot
/// refuse to replace", never "the destination exists". `EINVAL` is also what
/// rename answers for a directory moved into itself; the fallback's own
/// rename then answers the same `EINVAL`, so nothing is hidden by going on.
/// Read from the raw errno, not from `io::ErrorKind`, whose mapping of these
/// values differs by platform.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple")),
    allow(dead_code, reason = "only a native arm asks")
)]
pub(super) fn native_unsupported(errnos: &Errnos, raw: i32) -> bool {
    raw == errnos.inval || raw == errnos.nosys || raw == errnos.notsup || raw == errnos.opnotsupp
}

/// Whether a link's errno means the filesystem has no hard links. `EPERM` is
/// how FAT and its relatives say so; it counts only for a regular file,
/// because every filesystem answers it for a directory.
pub(super) fn link_unsupported(errnos: &Errnos, raw: Option<i32>, regular_file: bool) -> bool {
    raw.is_some_and(|raw| {
        raw == errnos.notsup
            || raw == errnos.opnotsupp
            || raw == errnos.nosys
            || (regular_file && raw == errnos.perm)
    })
}

/// `linkat` of one leaf to another. It never follows a final symlink and
/// refuses an existing destination with `EEXIST`.
fn link(from_dir: &Dir, from_leaf: &OsStr, to_dir: &Dir, to_leaf: &OsStr) -> io::Result<()> {
    #[cfg(test)]
    if super::hooks::forced() == super::hooks::Arm::Copy {
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    }
    #[cfg(any(test, feature = "test-hooks"))]
    if super::copy_arm_faults::active() {
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    }
    hook!(Link)?;
    from_dir.hard_link(from_leaf, to_dir, to_leaf)
}

/// Remove a private name whose entry has another name by now. A failure
/// strands a hidden second name for the entry, which loses nothing, so it is
/// logged and the operation that got this far still succeeds.
fn unlink_private(dir: &Dir, leaf: &OsStr) {
    if let Err(error) = dir.remove_file(leaf) {
        tracing::warn!(name = ?leaf, %error, "private name left behind after its entry was published");
    }
}

/// Remove the stage name `leaf` of a published file only while it still
/// holds the staged file `made`, looked at without following a link; the
/// caller keeps `made` alive until this returns. Another writer can put its
/// own entry at the name while the publication runs, and that entry is left
/// with a warning: the publication still succeeds, with at most a private
/// name left behind. What stays open is the window between this look and the
/// unlink, two adjacent calls.
fn remove_stage(dir: &Dir, leaf: &OsStr, made: NodeId) {
    match file_identity::file_at(dir, leaf) {
        Ok(Some(now)) if now.node() == made => unlink_private(dir, leaf),
        Ok(_) => {
            tracing::warn!(name = ?leaf, "a published stage's name holds another writer's entry, left in place");
        }
        Err(error) => {
            tracing::warn!(name = ?leaf, %error, "a published stage's name could not be looked at, left in place");
        }
    }
}

fn exists(leaf: &OsStr) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("destination exists: {}", leaf.display()),
    )
}

/// Whether a link's `error` is a taken destination answered as `EPERM`.
/// sshfs answers a link onto an existing name that way, since SFTP v3 has no
/// status for it, and `EPERM` is also how a filesystem without hard links
/// refuses every link; a destination name that exists tells the two apart.
fn eperm_over_taken(error: &io::Error, to_dir: &Dir, to_leaf: &OsStr) -> bool {
    error.raw_os_error() == Some(PLATFORM.perm) && to_dir.symlink_metadata(to_leaf).is_ok()
}

/// Publish a private file without the native call: a link and an unlink of
/// the stage name, or, where the filesystem has no hard links, an exclusive
/// create written in place. `Ok(None)` means the staged file itself has the
/// new name; `Ok(Some(_))` identifies the copy that has it. `made` is the
/// file the stage name must still be for the copy to read it, and `verify`
/// asks the copy to read the destination back before it counts as placed.
/// The stage name is removed on success only when `unlink_stage` says so,
/// and only while it still holds `made`.
pub(super) fn publish_file(
    ends: &Ends<'_>,
    made: NodeId,
    unlink_stage: bool,
    verify: bool,
) -> io::Result<Option<FileId>> {
    if link_stage(ends, made, unlink_stage)? {
        return Ok(None);
    }
    #[cfg(test)]
    super::hooks::note_file_arm(super::hooks::Arm::Copy);
    copy_exclusive(ends, made, unlink_stage, verify).map(Some)
}

/// [`publish_file`] without its copy arm, for a publication whose name must
/// show nothing or the whole file: a link and an unlink of the stage name.
/// Where the filesystem has no hard links nothing is made at the
/// destination, the stage keeps its name, and the answer is
/// [`super::no_whole_arm`].
pub(super) fn publish_file_linked(ends: &Ends<'_>, made: NodeId) -> io::Result<()> {
    if link_stage(ends, made, true)? {
        return Ok(());
    }
    Err(super::no_whole_arm(ends.to_leaf))
}

/// The link arm of a file publication: `Ok(true)` once the stage is linked
/// at the destination (and its stage name removed, when `unlink_stage` says
/// so, while it still holds `made`), `Ok(false)` where the filesystem has no
/// hard links, with nothing made at the destination.
fn link_stage(ends: &Ends<'_>, made: NodeId, unlink_stage: bool) -> io::Result<bool> {
    match link(ends.from_dir, ends.from_leaf, ends.to_dir, ends.to_leaf) {
        Ok(()) => {
            #[cfg(test)]
            super::hooks::note_file_arm(super::hooks::Arm::Link);
            let _ = hook!(Linked);
            if unlink_stage {
                // The destination's link keeps `made` alive, so no other
                // file can have its identity at the stage name meanwhile.
                remove_stage(ends.from_dir, ends.from_leaf, made);
            }
            Ok(true)
        }
        Err(error) if eperm_over_taken(&error, ends.to_dir, ends.to_leaf) => {
            Err(exists(ends.to_leaf))
        }
        Err(error) if link_unsupported(&PLATFORM, error.raw_os_error(), true) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The last arm: create the destination exclusively and write the stage into
/// it. A reader can see a prefix of the file while this runs, and a crash
/// leaves a partial file at the destination with the whole content still in
/// the stage; it runs only where the filesystem has neither a no-replace
/// rename nor hard links.
///
/// Writing through the created handle says nothing about what the
/// destination name holds: another writer can replace or remove the name,
/// or write into the file, while the copy runs. So before the stage is
/// removed the destination is proved to be this call's: the name still holds
/// the created file, the file is as long as what was copied and, when
/// `verify` asks, it reads back as the stage's bytes with no change while it
/// is read. A failed proof keeps the stage and leaves the destination as it
/// is, and is [`lost_after_create`]: this call made the name and exposed
/// bytes there, so it is never answered as a taken name or a missing path.
/// The exclusive create's own `ErrorKind::AlreadyExists` is the taken name,
/// with nothing published. Every failure between the exclusive create and
/// the proof, the first read of the created file's identity included, keeps
/// the stage and goes through [`remove_partial`], so a file this call made
/// does not hold the name against the next attempt.
fn copy_exclusive(
    ends: &Ends<'_>,
    made: NodeId,
    unlink_stage: bool,
    verify: bool,
) -> io::Result<FileId> {
    let not_the_stage = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "staged file is no longer the file its writer made: {}",
                ends.from_leaf.display()
            ),
        )
    };
    // One open of the single leaf, which reads nothing through a symlink at
    // the stage name (`O_NOFOLLOW`) and which a FIFO put there cannot hold
    // (`O_NONBLOCK`); what it opened is then checked on that same handle.
    let opened = rustix::fs::openat(
        ends.from_dir,
        ends.from_leaf,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    );
    let mut source = match opened {
        Ok(fd) => cap_std::fs::File::from_std(std::fs::File::from(fd)),
        Err(errno) if file_identity::names_a_symlink(errno) => return Err(not_the_stage()),
        Err(errno) => return Err(errno.into()),
    };
    let source_meta = source.metadata()?;
    if NodeId::from_metadata(&source_meta) != made || !source_meta.file_type().is_file() {
        return Err(not_the_stage());
    }
    let staged_len = source_meta.len();
    // Owner-only until the bytes are in: the intended mode is set below,
    // once nothing partial can be read through it. Readable, so a verified
    // copy reads back through this same handle.
    let mut create = OpenOptions::new();
    create.read(true).write(true).create_new(true).mode(0o600);
    let mut target = ends.to_dir.open_with(ends.to_leaf, &create)?;
    let mut written = Written::default();
    let copied = (|| {
        hook!(Created)?;
        // The handle stays open to the end, so this inode cannot be reused
        // by another file while the checks below compare against it.
        let created = NodeId::from_metadata(&target.metadata()?);
        hook!(Copy)?;
        copy_hashed(&mut source, &mut target, &mut written)?;
        if written.len != staged_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "staged file changed while it was copied: {}",
                    ends.from_leaf.display()
                ),
            ));
        }
        // Before the sync, so one sync makes the bytes and the mode durable.
        target.set_permissions(source_meta.permissions())?;
        target.sync_all()?;
        hook!(CopySynced)?;
        #[cfg(any(test, feature = "test-hooks"))]
        super::copy_arm_faults::interfere(ends.to_dir, ends.to_leaf)?;
        Ok(created)
    })();
    let created = match copied {
        Ok(created) => created,
        Err(error) => {
            let _ = hook!(CopyFailed);
            remove_partial(ends, &mut target, &written);
            return Err(error);
        }
    };
    let copy = prove_copy(
        ends,
        &mut target,
        created,
        written.len,
        verify.then(|| written.digest()),
    )?;
    if unlink_stage {
        remove_stage(ends.from_dir, ends.from_leaf, made);
    }
    // Held open past the look at the stage name, so no other file can have
    // the staged file's identity there.
    drop(source);
    Ok(copy)
}

type Sha256Sum = [u8; 32];

/// What a copy has written so far: how many bytes, and the SHA-256 of
/// exactly those bytes. Both move write by write, so a copy that fails part
/// way, or at a later step, still knows which bytes are its own.
#[derive(Default)]
struct Written {
    len: u64,
    hasher: sha2::Sha256,
}

impl Written {
    fn record(&mut self, bytes: &[u8]) {
        use sha2::Digest as _;
        self.hasher.update(bytes);
        self.len += bytes.len() as u64;
    }

    fn digest(&self) -> Sha256Sum {
        use sha2::Digest as _;
        self.hasher.clone().finalize().into()
    }
}

/// Copy `from` into `to` to the end, recording in `written` each byte as it
/// is written, so a failure part way still says what this call wrote.
fn copy_hashed(
    from: &mut impl io::Read,
    to: &mut impl io::Write,
    written: &mut Written,
) -> io::Result<()> {
    let mut buf = vec![0; 64 * 1024];
    loop {
        let read = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let mut chunk = &buf[..read];
        while !chunk.is_empty() {
            match to.write(chunk) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(wrote) => {
                    written.record(&chunk[..wrote]);
                    chunk = &chunk[wrote..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// The SHA-256 of `from`, read to the end.
fn hash_to_end(from: &mut impl io::Read) -> io::Result<Sha256Sum> {
    let mut read = Written::default();
    copy_hashed(from, &mut io::sink(), &mut read)?;
    Ok(read.digest())
}

/// How the file behind a copy's held handle compares with what the copy
/// wrote.
enum Readback {
    /// Exactly that, unchanged while it was read: the file's identity.
    Same(FileId),
    /// Not a regular file.
    NotAFile,
    /// Another length.
    Length,
    /// Other bytes, or a file written while it was read.
    Bytes,
}

/// Compare the file behind `target` with a copy of `len` bytes and, when
/// `digest` is given, those bytes: read back through the handle from the
/// start, with the identity (`FileId`: length and times included) the same
/// before and after the read.
fn read_back(
    target: &mut cap_std::fs::File,
    len: u64,
    digest: Option<Sha256Sum>,
) -> io::Result<Readback> {
    use std::io::Seek as _;
    let meta = target.metadata()?;
    let Some(before) = FileId::from_metadata(&meta) else {
        return Ok(Readback::NotAFile);
    };
    if meta.len() != len {
        return Ok(Readback::Length);
    }
    if let Some(digest) = digest {
        target.seek(io::SeekFrom::Start(0))?;
        let read = hash_to_end(target)?;
        let after = FileId::from_metadata(&target.metadata()?);
        if read != digest || after != Some(before) {
            return Ok(Readback::Bytes);
        }
    }
    Ok(Readback::Same(before))
}

/// Remove the partial file a failed copy left, only when it is provably what
/// this call wrote and nothing else. First through the held handle: the file
/// is `written.len` bytes long and reads back as `written`'s digest, its
/// identity unchanged while it is read. Then the name, looked at last and
/// without following a link: it still holds the created file with the
/// identity the read saw (`FileId`: length and times included), so a write
/// into the file that lands after the read and before this look leaves it
/// too. Every other case is another writer's entry or holds another
/// writer's bytes, and the destination is left with a warning that names the
/// case; so it is when the proof cannot read the file. The proof needs
/// nothing the copy read before it failed: the identity it compares the name
/// with, and the node that tells a written file from another writer's entry
/// in the warning, are the ones its own read through the handle saw. What
/// stays open is the time from the look at the name to the unlink, two
/// adjacent calls.
fn remove_partial(ends: &Ends<'_>, target: &mut cap_std::fs::File, written: &Written) {
    let left = |case: &str| {
        tracing::warn!(name = ?ends.to_leaf, case, "a failed copy's destination is not removed");
    };
    let before = match read_back(target, written.len, Some(written.digest())) {
        Ok(Readback::Same(before)) => before,
        Ok(Readback::NotAFile) => return left("the created entry is not a regular file"),
        Ok(Readback::Length) => return left("it is not as long as what the copy wrote"),
        Ok(Readback::Bytes) => return left("it holds bytes the copy did not write"),
        Err(error) => {
            tracing::warn!(name = ?ends.to_leaf, %error, "a failed copy's destination is not removed: it could not be read back");
            return;
        }
    };
    match ends.to_dir.symlink_metadata(ends.to_leaf) {
        Ok(meta) if FileId::from_metadata(&meta) == Some(before) => {
            if let Err(cleanup) = ends.to_dir.remove_file(ends.to_leaf) {
                tracing::warn!(name = ?ends.to_leaf, %cleanup, "partial copy left at its destination");
            }
        }
        Ok(meta) if NodeId::from_metadata(&meta) == before.node() => {
            left("it holds bytes the copy did not write");
        }
        Ok(_) => left("its name holds another writer's entry"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            left("another writer removed its name");
        }
        Err(error) => {
            tracing::warn!(name = ?ends.to_leaf, %error, "a failed copy's destination is not removed: its name could not be looked at");
        }
    }
}

/// Prove that the destination of a finished copy is this publication's, and
/// answer its identity: the file is `copied` bytes long, reads back as
/// `digest` when one is given, without changing while it is read, and the
/// name still holds it with that identity (`FileId`: length and times
/// included), so a write into the file that lands after the read and before
/// the look at the name is caught too. The name is looked at last, so the
/// window in which another writer can take it before the stage is removed is
/// the shortest. A destination written by another writer, replaced or
/// removed is [`lost_after_create`]; another error of the proof is answered
/// as it is.
fn prove_copy(
    ends: &Ends<'_>,
    target: &mut cap_std::fs::File,
    created: NodeId,
    copied: u64,
    digest: Option<Sha256Sum>,
) -> io::Result<FileId> {
    let before = match read_back(target, copied, digest)? {
        Readback::Same(before) => before,
        Readback::NotAFile => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "copied entry is not a file",
            ))
        }
        Readback::Length | Readback::Bytes => {
            return Err(lost_after_create(ends.to_leaf, Loss::Written))
        }
    };
    match ends.to_dir.symlink_metadata(ends.to_leaf) {
        Ok(meta) if FileId::from_metadata(&meta) == Some(before) => Ok(before),
        Ok(meta) if NodeId::from_metadata(&meta) == created => {
            Err(lost_after_create(ends.to_leaf, Loss::Written))
        }
        Ok(_) => Err(lost_after_create(ends.to_leaf, Loss::Replaced)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(lost_after_create(ends.to_leaf, Loss::Removed))
        }
        Err(error) => Err(error),
    }
}

/// [`super::publish_inode`] without the native call: a link, then an unlink
/// of the private name.
pub(super) fn publish_inode(ends: &Ends<'_>) -> io::Result<()> {
    let error = match link(ends.from_dir, ends.from_leaf, ends.to_dir, ends.to_leaf) {
        Ok(()) => {
            unlink_private(ends.from_dir, ends.from_leaf);
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error),
        Err(error) if eperm_over_taken(&error, ends.to_dir, ends.to_leaf) => {
            return Err(exists(ends.to_leaf))
        }
        Err(error) => error,
    };
    let hidden = ends.from_dir.symlink_metadata(ends.from_leaf)?.file_type();
    if hidden.is_symlink() {
        // `symlinkat` refuses an existing name like a link does.
        let target = rustix::fs::readlinkat(ends.from_dir, ends.from_leaf, Vec::new())?;
        rustix::fs::symlinkat(&*target, ends.to_dir, ends.to_leaf)?;
        unlink_private(ends.from_dir, ends.from_leaf);
        return Ok(());
    }
    if link_unsupported(&PLATFORM, error.raw_os_error(), hidden.is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this filesystem has neither a no-replace rename nor hard links",
        ));
    }
    Err(error)
}

/// [`super::move_entry`] without the native call.
pub(super) fn move_entry(ends: &Ends<'_>) -> Result<(), MoveError> {
    let source = ends
        .from_dir
        .symlink_metadata(ends.from_leaf)
        .map_err(MoveError::untouched)?
        .file_type();
    if source.is_dir() {
        return move_dir(ends).map_err(MoveError::untouched);
    }
    if !source.is_file() {
        return Err(MoveError {
            refusal: Refusal::Special,
            detached: None,
        });
    }
    // An early refusal only: the link below is what refuses a destination
    // that appears after this look.
    match ends.to_dir.symlink_metadata(ends.to_leaf) {
        Ok(_) => return Err(MoveError::untouched(exists(ends.to_leaf))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(MoveError::untouched(error)),
    }
    hook!(MoveChecked).map_err(MoveError::untouched)?;
    let hidden = detach(ends.from_dir, ends.from_leaf, ends.to_dir)?;
    let published =
        hook!(MoveDetached).and_then(|()| link(ends.from_dir, &hidden, ends.to_dir, ends.to_leaf));
    match published {
        Ok(()) => {
            unlink_private(ends.from_dir, &hidden);
            Ok(())
        }
        // The source is under its private name and the destination is not
        // this call's: the caller puts the source back.
        Err(error) => Err(MoveError {
            refusal: Refusal::Io(if eperm_over_taken(&error, ends.to_dir, ends.to_leaf) {
                exists(ends.to_leaf)
            } else {
                error
            }),
            detached: Some(hidden.into()),
        }),
    }
}

/// Take the regular file `from_leaf` to a fresh private name in `from_dir`
/// and answer that name. Refused with nothing touched where the file cannot
/// be linked into `link_dir`, since a link is how it gets a name again.
///
/// The file is renamed onto an empty file made for it. Landing on a regular
/// file is what makes the kernel refuse a directory swapped in at the source
/// (`ENOTDIR`), and of two calls taking one source exactly one rename finds
/// it; the other sees `ENOENT`. The source is never opened, so a file with
/// no permission bits moves and a FIFO put there cannot block.
pub(super) fn detach(
    from_dir: &Dir,
    from_leaf: &OsStr,
    link_dir: &Dir,
) -> Result<OsString, MoveError> {
    let hidden = OsString::from(claim_hidden(from_dir).map_err(MoveError::untouched)?);
    let give_up = |refusal: Refusal| {
        unlink_private(from_dir, &hidden);
        MoveError {
            refusal,
            detached: None,
        }
    };

    // Link the source itself to a private name, and remove that name again.
    // A link can be refused for the one inode (a file the caller neither
    // owns nor can write, under protected_hardlinks; a full link count; an
    // immutable file) where a rename of it is not, and the refusal has to
    // come now, while the source still has its name, not after the detach,
    // where the same refusal would also stop the way back.
    let probe = with_fresh_name(|name| link(from_dir, from_leaf, link_dir, OsStr::new(name)));
    let probe = match probe {
        Ok(((), name)) => name,
        Err(error) if link_unsupported(&PLATFORM, error.raw_os_error(), true) => {
            // `EPERM` is also what a link of a directory answers. A source
            // that stopped being a regular file since the caller's look was
            // replaced by another writer; that is not the filesystem's
            // limit, and saying so would send the caller the wrong way.
            let still_a_file = from_dir
                .symlink_metadata(from_leaf)
                .is_ok_and(|meta| meta.file_type().is_file());
            return Err(give_up(if still_a_file {
                Refusal::Unsupported
            } else {
                Refusal::Io(io::Error::other(format!(
                    "the source was replaced while it was being moved: {}",
                    from_leaf.display()
                )))
            }));
        }
        Err(error) => return Err(give_up(Refusal::Io(error))),
    };
    let probed = link_dir
        .symlink_metadata(&probe)
        .map(|meta| meta.file_type());
    let removed = link_dir.remove_file(&probe);
    if let Err(error) = &removed {
        tracing::warn!(?probe, %error, "a link probe could not be removed: the moved file keeps a second name under it");
    }
    match (probed, removed) {
        (Ok(kind), Ok(())) if kind.is_file() => {}
        // A symlink or a special file took the source's name before the
        // probe, which linked it under a name nobody else knows.
        (Ok(_), Ok(())) => return Err(give_up(Refusal::Special)),
        (Err(error), _) | (_, Err(error)) => return Err(give_up(Refusal::Io(error))),
    }
    if let Err(error) = hook!(MoveProbed) {
        return Err(give_up(Refusal::Io(error)));
    }

    if let Err(error) = from_dir.rename(from_leaf, from_dir, &hidden) {
        return Err(give_up(Refusal::Io(error)));
    }
    // Whatever had the name at the rename is under the private name now. A
    // symlink or a special file put there since the probe goes back.
    let detached = |refusal: Refusal| MoveError {
        refusal,
        detached: Some(hidden.clone().into()),
    };
    match from_dir.symlink_metadata(&hidden) {
        Ok(meta) if meta.file_type().is_file() => Ok(hidden),
        Ok(_) => Err(detached(Refusal::Special)),
        Err(error) => Err(detached(Refusal::Io(error))),
    }
}

/// [`detach`] with both private names given by the caller, which also
/// asks what they hold and unlinks `probe` itself: the source is linked to
/// `probe` in `link_dir`, `between` is called twice, the first time for
/// the caller to unlink `probe`, and the source is renamed onto `hidden`
/// in its own folder, after which `between` is called once more. An error
/// of `between` stops the call with nothing undone. No name is claimed or
/// unlinked here and nothing is looked at: a link the filesystem cannot
/// make leaves the source as it is.
pub(super) fn detach_planned(
    from_dir: &Dir,
    from_leaf: &OsStr,
    link_dir: &Dir,
    hidden: &OsStr,
    probe: &OsStr,
    between: &mut dyn FnMut(Detaching) -> io::Result<()>,
) -> Result<(), MoveError> {
    if let Err(error) = link(from_dir, from_leaf, link_dir, probe) {
        if !link_unsupported(&PLATFORM, error.raw_os_error(), true) {
            return Err(MoveError::untouched(error));
        }
        // `EPERM` is also what a link of a directory answers: a source
        // that is no longer a regular file was replaced by another writer.
        let still_a_file = from_dir
            .symlink_metadata(from_leaf)
            .is_ok_and(|meta| meta.file_type().is_file());
        return Err(MoveError {
            refusal: if still_a_file {
                Refusal::Unsupported
            } else {
                Refusal::Io(io::Error::other(format!(
                    "the source was replaced while it was being moved: {}",
                    from_leaf.display()
                )))
            },
            detached: None,
        });
    }
    between(Detaching::ProbeLinked).map_err(MoveError::untouched)?;
    between(Detaching::ProbeRemoved).map_err(MoveError::untouched)?;
    from_dir
        .rename(from_leaf, from_dir, hidden)
        .map_err(MoveError::untouched)?;
    between(Detaching::Detached).map_err(|error| MoveError {
        refusal: Refusal::Io(error),
        detached: Some(hidden.into()),
    })
}

/// [`publish_inode`]'s link without its unlink: the entry has both names
/// afterwards. A taken destination is `ErrorKind::AlreadyExists`, an
/// `EPERM` over an existing name included.
pub(super) fn link_planned(ends: &Ends<'_>) -> io::Result<()> {
    match link(ends.from_dir, ends.from_leaf, ends.to_dir, ends.to_leaf) {
        Err(error) if eperm_over_taken(&error, ends.to_dir, ends.to_leaf) => {
            Err(exists(ends.to_leaf))
        }
        answer => answer,
    }
}

static FALLBACK_LOCK: Mutex<()> = Mutex::new(());

/// [`super::move_owned`] without the native call: a look that finds the
/// destination absent and a plain rename, under the lock [`move_dir`] holds.
/// No other writer makes an owned name, so the window between the two is
/// left to this process's own moves, which the lock serializes.
pub(super) fn move_owned(ends: &Ends<'_>) -> io::Result<()> {
    let _serial = FALLBACK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    match ends.to_dir.symlink_metadata(ends.to_leaf) {
        Ok(_) => return Err(exists(ends.to_leaf)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    rustix::fs::renameat(ends.from_dir, ends.from_leaf, ends.to_dir, ends.to_leaf)
        .map_err(io::Error::from)
}

/// [`super::move_to_visible`] without the native call. A directory moves as
/// [`move_dir`] moves one. Anything else is linked to the destination, the
/// one call that refuses an existing name, and then loses its own name;
/// where the filesystem has no hard links, or none for that kind of entry,
/// it goes by [`move_owned`]'s look and plain rename instead, which is all
/// such a filesystem leaves: refusing it would keep the entry under a name
/// nothing shows, at every later try. Any other refusal of the link is the
/// answer, with the entry where it is.
pub(super) fn move_to_visible(ends: &Ends<'_>) -> io::Result<()> {
    let source = ends.from_dir.symlink_metadata(ends.from_leaf)?.file_type();
    if source.is_dir() {
        return move_dir(ends);
    }
    if let Err(error) = link(ends.from_dir, ends.from_leaf, ends.to_dir, ends.to_leaf) {
        if eperm_over_taken(&error, ends.to_dir, ends.to_leaf) {
            return Err(exists(ends.to_leaf));
        }
        // `EPERM` is counted for every entry here: none is a directory.
        if link_unsupported(&PLATFORM, error.raw_os_error(), true) {
            return move_owned(ends);
        }
        return Err(error);
    }
    hook!(MoveLinked)?;
    ends.from_dir.remove_file(ends.from_leaf)
}

/// A directory cannot be linked, so its move without the native call is a
/// check and a plain rename under one process-wide lock: two moves in this
/// process cannot both see the destination free. The source is named with a
/// trailing slash, which makes the kernel refuse one that is no longer a
/// directory, and rename(2) refuses a directory moved onto a file or a
/// non-empty directory. What another writer can still do inside the window
/// is described in the module text.
pub(super) fn move_dir(ends: &Ends<'_>) -> io::Result<()> {
    let _serial = FALLBACK_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if !ends
        .from_dir
        .symlink_metadata(ends.from_leaf)?
        .file_type()
        .is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!(
                "source is no longer a directory: {}",
                ends.from_leaf.display()
            ),
        ));
    }
    match ends.to_dir.symlink_metadata(ends.to_leaf) {
        Ok(_) => return Err(exists(ends.to_leaf)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    hook!(DirWindow)?;
    let mut source = ends.from_leaf.to_os_string();
    source.push("/");
    match rustix::fs::renameat(ends.from_dir, &*source, ends.to_dir, ends.to_leaf) {
        Ok(()) => Ok(()),
        // The kernel refused to put the directory over a file or a
        // non-empty directory that took the destination inside the window:
        // a taken destination, answered as every other arm answers one.
        Err(errno)
            if matches!(
                io::Error::from(errno).kind(),
                io::ErrorKind::NotADirectory | io::ErrorKind::DirectoryNotEmpty
            ) && ends.to_dir.symlink_metadata(ends.to_leaf).is_ok() =>
        {
            Err(exists(ends.to_leaf))
        }
        Err(errno) => Err(errno.into()),
    }
}

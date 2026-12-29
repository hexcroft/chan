use cap_std::fs::{Dir, File, OpenOptions};
use std::ffi::OsStr;
use std::io;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::file_identity::{self, NodeId};

pub(super) const PREFIX: &str = ".chan-write-";
const CREATE_MARKER: &str = "new-";
const COLLISION_ATTEMPTS: usize = 128;
static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub(crate) enum AtomicWriteDestination {
    Create,
    Replace,
}

#[cfg(target_os = "linux")]
impl AtomicWriteDestination {
    pub(crate) fn from_temp_name(name: &str) -> Option<Self> {
        let suffix = name.strip_prefix(PREFIX)?;
        Some(if suffix.starts_with(CREATE_MARKER) {
            Self::Create
        } else {
            Self::Replace
        })
    }
}

fn temp_name(destination: AtomicWriteDestination, sequence: u64) -> String {
    let marker = match destination {
        AtomicWriteDestination::Create => CREATE_MARKER,
        AtomicWriteDestination::Replace => "",
    };
    format!("{PREFIX}{marker}{:x}-{sequence:016x}", std::process::id())
}

/// Whether `name` has the exact shape [`temp_name`] gives every name this
/// writer makes: the prefix, the create marker or nothing, the process id
/// in one to eight lowercase hex digits, a `-`, and the sequence in sixteen
/// lowercase hex digits, with nothing after it. Narrower than the reserved
/// namespace, which is the prefix alone: a name with anything else after
/// the prefix, a `.` or a `~` included, is not one this writer made.
pub(crate) fn is_made_temp_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(PREFIX) else {
        return false;
    };
    let rest = rest.strip_prefix(CREATE_MARKER).unwrap_or(rest);
    let Some((pid, sequence)) = rest.split_once('-') else {
        return false;
    };
    let hex = |part: &str| {
        part.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    (1..=8).contains(&pid.len()) && hex(pid) && sequence.len() == 16 && hex(sequence)
}

fn create_named<T>(
    destination: AtomicWriteDestination,
    counter: &AtomicU64,
    mut create: impl FnMut(&str) -> io::Result<T>,
) -> io::Result<(T, String)> {
    for _ in 0..COLLISION_ATTEMPTS {
        let name = temp_name(destination, counter.fetch_add(1, Ordering::Relaxed));
        match create(&name) {
            Ok(value) => return Ok((value, name)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "atomic write temporary names occupied",
    ))
}

/// Call `create` with fresh names from the reserved namespace until one is
/// free: a name it answers `ErrorKind::AlreadyExists` for is skipped. The
/// names carry the create marker, so the watcher reads an entry's later move
/// from one to a visible name as that name created, and nothing lists,
/// copies or indexes an entry while it has one. Answers `create`'s value and
/// the name it took.
pub(crate) fn with_fresh_name<T>(
    create: impl FnMut(&str) -> io::Result<T>,
) -> io::Result<(T, String)> {
    create_named(AtomicWriteDestination::Create, &NEXT_NAME, create)
}

/// Claim a fresh reserved name in `parent` with an empty file made by an
/// exclusive create, and answer the name. The file has no permission bits,
/// so no program can open it by name; it exists to be renamed onto or
/// removed by the caller that claimed it.
#[cfg(unix)]
pub(crate) fn claim_hidden(parent: &Dir) -> io::Result<String> {
    use cap_std::fs::OpenOptionsExt as _;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0);
    let (file, name) = with_fresh_name(|name| parent.open_with(name, &options))?;
    drop(file);
    Ok(name)
}

/// A fresh name of the reserved namespace that `taken` does not hold, with
/// nothing made under it: the names are drawn from the counter every
/// temporary of this process is named from, in the spelling of a create, so
/// no temporary of this process is ever given one, and each is asked of
/// `taken` until one is free. The name is the caller's to make an entry
/// under later, in a folder of its choosing, by a call that takes it only
/// while nothing has it.
pub(crate) fn reserve_name(taken: &dyn Fn(&str) -> bool) -> String {
    let draw = || {
        temp_name(
            AtomicWriteDestination::Create,
            NEXT_NAME.fetch_add(1, Ordering::Relaxed),
        )
    };
    #[cfg(any(test, feature = "test-hooks"))]
    let mut name = crate::move_hooks::fed_name().unwrap_or_else(draw);
    #[cfg(not(any(test, feature = "test-hooks")))]
    let mut name = draw();
    while taken(&name) {
        name = draw();
    }
    name
}

/// Claim the name `leaf` in `parent` with an empty file made by an exclusive
/// create, and answer the handle that made it: the proof, for as long as it
/// is open, of which file the caller made. The file has no permission bits,
/// so no program can open it by name. A name that holds any entry is
/// refused with `ErrorKind::AlreadyExists`, and nothing is made.
#[cfg(unix)]
pub(crate) fn claim_named(parent: &Dir, leaf: &str) -> io::Result<File> {
    use cap_std::fs::OpenOptionsExt as _;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0);
    parent.open_with(leaf, &options)
}

/// `P` is how the temporary holds its parent: borrowed for a write that
/// publishes before its caller returns, or owned (a boxed `Dir`) for a
/// staged one that is published later, on another thread.
pub(crate) struct AtomicWriteTemp<P: Deref<Target = Dir>> {
    parent: P,
    name: Option<String>,
    file: Option<File>,
    /// The file the exclusive create made, read from its handle: cleanup
    /// removes the name only while it still holds this file.
    made: NodeId,
}

impl<P: Deref<Target = Dir>> AtomicWriteTemp<P> {
    pub(crate) fn new(parent: P, destination: AtomicWriteDestination) -> io::Result<Self> {
        Self::with_counter(parent, destination, &NEXT_NAME)
    }

    fn with_counter(
        parent: P,
        destination: AtomicWriteDestination,
        counter: &AtomicU64,
    ) -> io::Result<Self> {
        let (file, name) = create_named(destination, counter, |name| {
            parent.open_with(
                name,
                OpenOptions::new().read(true).write(true).create_new(true),
            )
        })?;
        let identity = file_identity::node_of(&file);
        #[cfg(all(test, unix))]
        let identity = identity_faults::take(&name).map_or(identity, Err);
        let made = match identity {
            Ok(made) => made,
            Err(error) => {
                // Without the identity nothing can tell that the name still
                // holds the file just made, and removing it by name could
                // remove another writer's file. The temporary keeps its
                // reserved name, which listings skip.
                tracing::warn!(?name, %error, "atomic write temporary left in place: its identity could not be read");
                return Err(error);
            }
        };
        Ok(Self {
            parent,
            name: Some(name),
            file: Some(file),
            made,
        })
    }

    pub(crate) fn as_file(&self) -> &File {
        self.file
            .as_ref()
            .expect("unpublished temporary has an open file")
    }

    pub(crate) fn as_file_mut(&mut self) -> &mut File {
        self.file
            .as_mut()
            .expect("unpublished temporary has an open file")
    }

    /// The directory the temporary was made in, which publication renames it in.
    pub(super) fn parent(&self) -> &Dir {
        &self.parent
    }

    /// Pin the file this temporary made, for a caller that must tell after
    /// the publication whether a name holds it: the file's whole number is
    /// read from the writable handle, and the temporary's own name is pinned
    /// against that number ([`file_identity::pin_at`]). The pin is a second
    /// handle of the file, so it outlives the writable one, which a
    /// publication closes before its rename. An error pins nothing and
    /// changes nothing of the temporary; a temporary whose handle is closed
    /// or whose name a publication took has nothing to pin, which is an
    /// error like any other.
    pub(crate) fn pin(&self) -> io::Result<file_identity::FilePin> {
        let file = self.file.as_ref().ok_or_else(|| {
            io::Error::other("atomic write temporary's handle was already closed")
        })?;
        let name = self.name.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "atomic write temporary was already published",
            )
        })?;
        let number = file_identity::FileNumber::of_handle(file)?;
        file_identity::pin_at(&self.parent, OsStr::new(name), number)
    }

    pub(super) fn replace(mut self, leaf: &OsStr) -> io::Result<()> {
        // Closing before the rename keeps close notifications on the reserved name.
        drop(self.file.take());
        self.parent.rename(
            self.name.as_ref().expect("temporary owns its name"),
            &self.parent,
            leaf,
        )?;
        self.name = None;
        Ok(())
    }

    /// Publish as `leaf` only where nothing has that name
    /// ([`crate::no_replace::publish`]): an entry that took the name refuses
    /// it with `ErrorKind::AlreadyExists`, and the temporary is removed as
    /// it drops.
    pub(super) fn publish_new(mut self, leaf: &OsStr) -> io::Result<()> {
        let name = self.name.as_ref().expect("temporary owns its name");
        // The stage is named by the handle that made it, read before the
        // handle closes; closing before the publication keeps close
        // notifications on the reserved name.
        let stage = crate::no_replace::PrivateStage::created_as(Path::new(name), self.as_file())?;
        drop(self.file.take());
        crate::no_replace::publish(&self.parent, stage, Path::new(leaf))?;
        self.name = None;
        Ok(())
    }

    /// [`publish_new`](Self::publish_new) by an arm that shows the whole
    /// file at once or nothing ([`crate::no_replace::publish_whole`]): where
    /// the filesystem has neither the no-replace rename nor hard links
    /// nothing is made at `leaf`, and the temporary is removed as it drops.
    pub(super) fn publish_new_whole(mut self, leaf: &OsStr) -> io::Result<()> {
        let name = self.name.as_ref().expect("temporary owns its name");
        let stage = crate::no_replace::PrivateStage::created_as(Path::new(name), self.as_file())?;
        drop(self.file.take());
        crate::no_replace::publish_whole(&self.parent, stage, Path::new(leaf))?;
        self.name = None;
        Ok(())
    }

    /// [`publish_new`](Self::publish_new), answering what it placed, for a
    /// caller that may have to take it back
    /// ([`crate::no_replace::publish_tracked`]).
    pub(crate) fn publish_new_tracked(
        mut self,
        leaf: &OsStr,
    ) -> io::Result<crate::no_replace::Placed> {
        let name = self.name.as_ref().expect("temporary owns its name");
        let stage = crate::no_replace::PrivateStage::created_as(Path::new(name), self.as_file())?;
        drop(self.file.take());
        let placed = crate::no_replace::publish_tracked(&self.parent, stage, Path::new(leaf))?;
        self.name = None;
        Ok(placed)
    }

    /// Close the temporary's handle, so this process writes it no more, and
    /// answer the file its name holds now, every mark included, while that
    /// is still the file this temporary made: `None` is a name another entry
    /// took, or a temporary already published. The temporary keeps its name
    /// and is still removed as it drops. The marks are read after the close
    /// because a platform may stamp a written file when its handle closes;
    /// a caller that keeps the answer can ask again later and compare, to
    /// learn whether anything touched the temporary in between.
    pub(crate) fn seal(&mut self) -> io::Result<Option<file_identity::FileId>> {
        drop(self.file.take());
        let Some(name) = self.name.as_deref() else {
            return Ok(None);
        };
        match file_identity::file_at(&self.parent, OsStr::new(name)) {
            Ok(now) => Ok(now.filter(|now| now.node() == self.made)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// [`publish_new_tracked`](Self::publish_new_tracked) for a temporary
    /// that outlives a refusal: `sealed` is what [`seal`](Self::seal)
    /// answered, and a name that no longer holds exactly that file is
    /// refused. Only a publication that placed the file takes the name from
    /// the temporary; after a refusal, or the answer that the native call is
    /// unavailable under `native_only`
    /// ([`crate::no_replace::publish_sealed`]), the temporary still owns its
    /// name, can be published again, and is removed as it drops.
    pub(crate) fn publish_new_sealed(
        &mut self,
        leaf: &OsStr,
        sealed: file_identity::FileId,
        native_only: bool,
    ) -> io::Result<crate::no_replace::SealedPublication> {
        drop(self.file.take());
        let name = self.name.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "atomic write temporary was already published",
            )
        })?;
        let published = crate::no_replace::publish_sealed(
            &self.parent,
            Path::new(name),
            crate::no_replace::Seal::File(sealed),
            &self.parent,
            Path::new(leaf),
            native_only,
        )?;
        if matches!(published, crate::no_replace::SealedPublication::Placed(_)) {
            self.name = None;
        }
        Ok(published)
    }

    pub(crate) fn close(mut self) -> io::Result<()> {
        drop(self.file.take());
        let name = self.name.take().expect("temporary owns its name");
        self.remove_own(&name)
    }

    /// Remove `name` while it still holds the file this temporary made,
    /// looked at without following a symlink. Another entry there is not
    /// this temporary's: a publication refused it, or another writer put it
    /// there. It is left and named in a warning.
    fn remove_own(&self, name: &str) -> io::Result<()> {
        match file_identity::file_at(&self.parent, OsStr::new(name))? {
            Some(now) if now.node() == self.made => self.parent.remove_file(name),
            _ => {
                tracing::warn!(
                    ?name,
                    "atomic write temporary's name holds another entry, left in place"
                );
                Ok(())
            }
        }
    }
}

impl<P: Deref<Target = Dir>> Drop for AtomicWriteTemp<P> {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(name) = self.name.take() {
            if let Err(error) = self.remove_own(&name) {
                tracing::warn!(?name, ?error, "atomic write temporary cleanup failed");
            }
        }
    }
}

/// Test-only: a failure of the next identity read of a temporary made on
/// this thread, right after its exclusive create. The fault runs with the
/// temporary's name, where another writer's swap of the name is staged, and
/// answers the error the read fails with.
#[cfg(all(test, unix))]
mod identity_faults {
    use std::cell::RefCell;
    use std::io;

    type Fault = Box<dyn FnOnce(&str) -> io::Error>;

    thread_local! {
        static NEXT: RefCell<Option<Fault>> = const { RefCell::new(None) };
    }

    pub(super) fn fail_next(fault: impl FnOnce(&str) -> io::Error + 'static) {
        NEXT.with(|next| *next.borrow_mut() = Some(Box::new(fault)));
    }

    pub(super) fn take(name: &str) -> Option<io::Error> {
        let fault = NEXT.with(|next| next.borrow_mut().take());
        fault.map(|fault| fault(name))
    }
}

/// A directory made under a reserved name by an exclusive `mkdir`, for work
/// that is built out of sight and then published from it. Dropping it removes
/// the directory and whatever is still inside.
pub(crate) struct AtomicWriteStage {
    dir: Option<Dir>,
    name: String,
}

impl AtomicWriteStage {
    pub(crate) fn new(parent: &Dir) -> io::Result<Self> {
        Self::with_counter(parent, &NEXT_NAME)
    }

    fn with_counter(parent: &Dir, counter: &AtomicU64) -> io::Result<Self> {
        let ((), name) = create_named(AtomicWriteDestination::Replace, counter, |name| {
            parent.create_dir(name)
        })?;
        match parent.open_dir(&name) {
            Ok(dir) => Ok(Self {
                dir: Some(dir),
                name,
            }),
            Err(error) => {
                if let Err(cleanup) = parent.remove_dir(&name) {
                    tracing::warn!(?name, ?cleanup, "atomic write stage cleanup failed");
                }
                Err(error)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn dir(&self) -> &Dir {
        self.dir
            .as_ref()
            .expect("atomic write stage is open until cleanup")
    }

    /// The stage's name in the directory it was made in.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for AtomicWriteStage {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            if let Err(error) = dir.remove_open_dir_all() {
                tracing::warn!(?error, "atomic write stage cleanup failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_ops::{
        self, AtomicWriteKind, IndexScopeDecision, IndexScopeExclusion, IndexScopePolicy,
        WalkFilter,
    };
    use crate::{ChanError, WorkspaceGeneration};
    use std::path::Path;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, Dir) {
        let root = TempDir::new().unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        (root, dir)
    }

    /// Every name the writer makes has its exact shape, of either
    /// destination, and no name that goes on after one, as a record's, a
    /// journal's or a numbered copy's would, has it; nor does any other
    /// name in the reserved namespace.
    #[test]
    fn made_names_have_the_writers_shape_and_no_record_name_does() {
        for destination in [
            AtomicWriteDestination::Create,
            AtomicWriteDestination::Replace,
        ] {
            for sequence in [0, 1, 0xabc, u64::MAX] {
                let name = temp_name(destination, sequence);
                assert!(is_made_temp_name(&name), "{name}");
                for tail in [".json", ".journal", ".json~2", ".journal~3", "-1"] {
                    let longer = format!("{name}{tail}");
                    assert!(!is_made_temp_name(&longer), "{longer}");
                }
            }
        }
        for name in [
            ".chan-write-",
            ".chan-write-leftover",
            ".chan-write-notes.md.json",
            ".chan-write-new-notes.md.journal",
            ".chan-write-1-000000000000000",
            ".chan-write-1-00000000000000000",
            ".chan-write-123456789-0000000000000000",
            ".chan-write--0000000000000000",
            ".chan-write-A-0000000000000000",
            ".chan-write-1-000000000000000G",
            ".chan-write-new-new-1-0000000000000000",
            "chan-write-1-0000000000000000",
        ] {
            assert!(!is_made_temp_name(name), "{name}");
        }
    }

    #[test]
    fn reserved_namespace_keeps_ordinary_user_names() {
        for name in [
            ".chan-write-",
            ".chan-write-new-123",
            ".chan-write-leftover",
        ] {
            assert!(fs_ops::is_atomic_write_temp_name(name), "reserved {name}");
        }
        for name in [
            "#123",
            "e7eec6ab-54ca-43fb-9f86-8120361e624a",
            ".chan-note",
            ".CHAN-WRITE-x",
            "notes.md",
        ] {
            assert!(!fs_ops::is_atomic_write_temp_name(name), "ordinary {name}");
        }
    }

    /// The watcher's rename cookie keys on the atomic writer's own prefix
    /// only: the trash's hidden name, reserved as it is, is not a write
    /// temporary of either destination.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_write_cookie_ignores_the_trash_hidden_name() {
        for name in [
            ".chan-trash-del-1",
            ".chan-trash-del-new-1",
            ".chan-trash-del-",
        ] {
            assert!(fs_ops::is_atomic_write_temp_name(name), "reserved {name}");
            assert!(
                AtomicWriteDestination::from_temp_name(name).is_none(),
                "{name}"
            );
        }
        assert!(matches!(
            AtomicWriteDestination::from_temp_name(".chan-write-new-1"),
            Some(AtomicWriteDestination::Create)
        ));
        assert!(matches!(
            AtomicWriteDestination::from_temp_name(".chan-write-1"),
            Some(AtomicWriteDestination::Replace)
        ));
    }

    #[test]
    fn reserved_orphans_and_stage_subtrees_are_hard_excluded_despite_negation() {
        let (root, dir) = fixture();
        dir.write(".gitignore", "!.chan-write-*/\n!.chan-write-*\n!*.md\n")
            .unwrap();
        dir.create_dir(".chan-write-stage").unwrap();
        dir.write(".chan-write-stage/keep.md", b"staged").unwrap();
        dir.write(".chan-write-orphan", b"keep on disk").unwrap();
        for name in ["#123", "e7eec6ab-54ca-43fb-9f86-8120361e624a", "note.md"] {
            dir.write(name, b"ordinary").unwrap();
        }
        let policy = IndexScopePolicy::new(
            root.path().to_path_buf(),
            WorkspaceGeneration::INITIAL,
            WalkFilter::new([] as [&str; 0]),
        )
        .unwrap();
        for (name, is_dir) in [
            (".chan-write-orphan", false),
            (".chan-write-stage", true),
            (".chan-write-stage/keep.md", false),
            ("nested/.chan-write-stage/keep.md", false),
        ] {
            assert_eq!(
                policy.decision(name, is_dir),
                IndexScopeDecision::Exclude(IndexScopeExclusion::Hard),
                "{name}"
            );
        }
        let paths: Vec<_> = fs_ops::walk_workspace_scoped(root.path(), &policy)
            .map(|entry| fs_ops::rel_path_text(entry.path().strip_prefix(root.path()).unwrap()))
            .collect();
        assert!(
            !paths.iter().any(|path| path.contains(".chan-write-")),
            "{paths:?}"
        );
        for name in ["#123", "e7eec6ab-54ca-43fb-9f86-8120361e624a", "note.md"] {
            assert!(
                paths.iter().any(|path| path == name),
                "ordinary {name}: {paths:?}"
            );
        }
        assert_eq!(dir.read(".chan-write-orphan").unwrap(), b"keep on disk");
    }

    #[test]
    fn temporary_collisions_keep_existing_files() {
        let (_root, dir) = fixture();
        let counter = AtomicU64::new(0);
        let occupied = temp_name(AtomicWriteDestination::Replace, 0);
        dir.write(&occupied, b"foreign").unwrap();
        let temporary =
            AtomicWriteTemp::with_counter(&dir, AtomicWriteDestination::Replace, &counter).unwrap();
        assert_ne!(temporary.name.as_ref().unwrap(), &occupied);
        drop(temporary);
        assert_eq!(dir.read(&occupied).unwrap(), b"foreign");
        assert_eq!(dir.entries().unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn temporary_collisions_keep_existing_symlinks_and_their_targets() {
        let (root, dir) = fixture();
        let counter = AtomicU64::new(0);
        let occupied = temp_name(AtomicWriteDestination::Replace, 0);
        dir.write("foreign.md", b"foreign").unwrap();
        std::os::unix::fs::symlink("foreign.md", root.path().join(&occupied)).unwrap();
        let temporary =
            AtomicWriteTemp::with_counter(&dir, AtomicWriteDestination::Replace, &counter).unwrap();
        assert_ne!(temporary.name.as_ref().unwrap(), &occupied);
        drop(temporary);
        assert_eq!(dir.read_link(&occupied).unwrap(), Path::new("foreign.md"));
        assert_eq!(dir.read("foreign.md").unwrap(), b"foreign");
        assert_eq!(dir.entries().unwrap().count(), 2);
    }

    /// Another file renamed over a temporary's name is another writer's:
    /// neither the drop nor the close of the temporary removes it.
    #[test]
    #[cfg(unix)]
    fn a_temporary_whose_name_another_file_took_leaves_that_file() {
        for close in [false, true] {
            let (root, dir) = fixture();
            let temporary = AtomicWriteTemp::new(&dir, AtomicWriteDestination::Create).unwrap();
            let name = temporary.name.clone().unwrap();
            std::fs::write(root.path().join("theirs"), b"theirs").unwrap();
            std::fs::rename(root.path().join("theirs"), root.path().join(&name)).unwrap();

            if close {
                temporary.close().unwrap();
            } else {
                drop(temporary);
            }

            assert_eq!(dir.read(&name).unwrap(), b"theirs", "close {close}");
            assert_eq!(dir.entries().unwrap().count(), 1, "close {close}");
        }
    }

    /// A temporary whose identity cannot be read after its exclusive create
    /// cannot tell that its name still holds the file it made, so it leaves
    /// the name: another file renamed over it there survives.
    #[test]
    #[cfg(unix)]
    fn a_temporary_whose_identity_cannot_be_read_leaves_its_name() {
        let (root, dir) = fixture();
        let faulted = std::rc::Rc::new(std::cell::RefCell::new(None));
        identity_faults::fail_next({
            let (faulted, root) = (std::rc::Rc::clone(&faulted), root.path().to_path_buf());
            move |name| {
                *faulted.borrow_mut() = Some(name.to_string());
                std::fs::write(root.join("theirs"), b"theirs").unwrap();
                std::fs::rename(root.join("theirs"), root.join(name)).unwrap();
                io::Error::other("injected identity failure")
            }
        });

        let error = match AtomicWriteTemp::new(&dir, AtomicWriteDestination::Create) {
            Ok(_) => panic!("the temporary was made without its identity"),
            Err(error) => error,
        };

        let name = faulted.borrow().clone().expect("the identity fault ran");
        assert_eq!(error.to_string(), "injected identity failure");
        let names: Vec<_> = dir
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, std::slice::from_ref(&name));
        assert_eq!(dir.read(&name).unwrap(), b"theirs");
    }

    #[test]
    fn collision_exhaustion_leaves_every_foreign_entry() {
        let (_root, dir) = fixture();
        let counter = AtomicU64::new(0);
        for sequence in 0..128 {
            dir.write(
                temp_name(AtomicWriteDestination::Replace, sequence),
                sequence.to_string(),
            )
            .unwrap();
        }
        let result = AtomicWriteTemp::with_counter(&dir, AtomicWriteDestination::Replace, &counter);
        assert!(matches!(result, Err(ref error) if error.kind() == io::ErrorKind::AlreadyExists));
        assert_eq!(counter.load(Ordering::Relaxed), 128);
        for sequence in 0..128 {
            assert_eq!(
                dir.read(temp_name(AtomicWriteDestination::Replace, sequence))
                    .unwrap(),
                sequence.to_string().as_bytes()
            );
        }
        assert_eq!(dir.entries().unwrap().count(), 128);
    }

    #[test]
    fn stream_failures_remove_the_temporary_and_preserve_the_target() {
        for failure in ["feed", "limit", "utf8", "utf8-tail"] {
            let (_root, dir) = fixture();
            dir.write("note.md", b"before").unwrap();
            let result = fs_ops::atomic_write_stream_in(
                &dir,
                Path::new("note.md"),
                AtomicWriteDestination::Replace,
                AtomicWriteKind::Text,
                8,
                true,
                fs_ops::Publication::Replace,
                |sink| {
                    sink.write_chunk(b"part")?;
                    match failure {
                        "feed" => Err(ChanError::Cancelled),
                        "limit" => sink.write_chunk(b"123456789"),
                        "utf8" => sink.write_chunk(&[0xff]),
                        "utf8-tail" => sink.write_chunk(&[0xc2]),
                        _ => unreachable!(),
                    }
                },
            );
            assert!(result.is_err(), "{failure}");
            assert_eq!(dir.read("note.md").unwrap(), b"before", "{failure}");
            assert_eq!(
                dir.entries().unwrap().count(),
                1,
                "no residue after {failure}"
            );
        }
    }

    #[test]
    fn failed_publication_cleans_only_the_owned_temporary() {
        let (_root, dir) = fixture();
        dir.create_dir("occupied").unwrap();
        dir.write("occupied/keep.md", b"keep").unwrap();
        assert!(fs_ops::atomic_write_stream_in(
            &dir,
            Path::new("occupied"),
            AtomicWriteDestination::Replace,
            AtomicWriteKind::Bytes,
            8,
            false,
            fs_ops::Publication::Replace,
            |sink| sink.write_chunk(b"bytes")
        )
        .is_err());
        assert_eq!(dir.read("occupied/keep.md").unwrap(), b"keep");
        assert_eq!(dir.entries().unwrap().count(), 1);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn sync_failure_reclaims_the_owned_name_without_publication() {
        let (_root, dir) = fixture();
        dir.write("note.md", b"before").unwrap();
        let result = (|| -> io::Result<()> {
            let mut temporary = AtomicWriteTemp::new(&dir, AtomicWriteDestination::Replace)?;
            // This descriptor rejects fsync without changing the owned directory entry.
            temporary.file = Some(File::from_std(std::fs::File::open("/dev/null")?));
            temporary.as_file().sync_all()?;
            temporary.replace(OsStr::new("note.md"))
        })();
        assert!(
            matches!(result, Err(ref error) if error.kind() == io::ErrorKind::InvalidInput),
            "{result:?}"
        );
        assert_eq!(dir.read("note.md").unwrap(), b"before");
        assert_eq!(dir.entries().unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn exclusive_publication_keeps_an_existing_symlink() {
        let (root, dir) = fixture();
        dir.write("foreign.md", b"foreign").unwrap();
        std::os::unix::fs::symlink("foreign.md", root.path().join("target.md")).unwrap();
        assert!(matches!(
            fs_ops::atomic_create_in(&dir, Path::new("target.md"), b"new", 8, true),
            Err(ChanError::PathAlreadyExists(_))
        ));
        assert_eq!(dir.read_link("target.md").unwrap(), Path::new("foreign.md"));
        assert_eq!(dir.read("foreign.md").unwrap(), b"foreign");
        assert_eq!(dir.entries().unwrap().count(), 2);
    }

    #[test]
    fn stream_names_mark_only_creations() {
        for destination in [
            AtomicWriteDestination::Create,
            AtomicWriteDestination::Replace,
        ] {
            let (_root, dir) = fixture();
            fs_ops::atomic_write_stream_in(
                &dir,
                Path::new("note.md"),
                destination,
                AtomicWriteKind::Text,
                8,
                true,
                fs_ops::Publication::Replace,
                |sink| {
                    let names: Vec<_> = dir
                        .entries()
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name())
                        .collect();
                    assert_eq!(names.len(), 1);
                    let name = names[0].to_str().unwrap();
                    assert!(
                        name.starts_with(".chan-write-"),
                        "reserved stream name: {name}"
                    );
                    assert_eq!(
                        name.starts_with(".chan-write-new-"),
                        matches!(destination, AtomicWriteDestination::Create)
                    );
                    sink.write_chunk(b"text")
                },
            )
            .unwrap();
            assert_eq!(dir.read("note.md").unwrap(), b"text");
            assert_eq!(dir.entries().unwrap().count(), 1);
        }
    }

    #[test]
    fn stage_names_are_reserved_and_cleanup_removes_the_whole_owned_stage() {
        let (_root, dir) = fixture();
        let stage = AtomicWriteStage::new(&dir).unwrap();
        let names: Vec<_> = dir
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(fs_ops::is_atomic_write_temp_name(
            names[0].to_str().unwrap()
        ));
        stage.dir().write("payload", b"bytes").unwrap();
        drop(stage);
        assert_eq!(dir.entries().unwrap().count(), 0);
    }

    /// The stage name is claimed by the exclusive `mkdir` itself, so a name
    /// another writer holds is skipped, and the cleanup of the stage that was
    /// made never reaches a directory it did not make.
    #[test]
    fn a_stage_takes_the_next_free_name_and_leaves_directories_holding_earlier_names_whole() {
        let (_root, dir) = fixture();
        let counter = AtomicU64::new(0);
        let held: Vec<String> = (0..2)
            .map(|sequence| temp_name(AtomicWriteDestination::Replace, sequence))
            .collect();
        for name in &held {
            dir.create_dir(name).unwrap();
            dir.write(Path::new(name).join("theirs.txt"), name.as_bytes())
                .unwrap();
        }

        let stage = AtomicWriteStage::with_counter(&dir, &counter).unwrap();

        assert_eq!(stage.name(), temp_name(AtomicWriteDestination::Replace, 2));
        stage.dir().write("payload", b"bytes").unwrap();
        drop(stage);
        let mut left: Vec<String> = dir
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, held);
        for name in &held {
            assert_eq!(dir.read_dir(name).unwrap().count(), 1, "{name}");
            assert_eq!(
                dir.read(Path::new(name).join("theirs.txt")).unwrap(),
                name.as_bytes(),
                "{name}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn streamed_replacement_preserves_mode() {
        use cap_std::fs::PermissionsExt;
        let (_root, dir) = fixture();
        dir.write("note.md", b"before").unwrap();
        dir.set_permissions("note.md", cap_std::fs::Permissions::from_mode(0o640))
            .unwrap();
        fs_ops::atomic_write_stream_in(
            &dir,
            Path::new("note.md"),
            AtomicWriteDestination::Replace,
            AtomicWriteKind::Text,
            8,
            true,
            fs_ops::Publication::Replace,
            |sink| sink.write_chunk(b"after"),
        )
        .unwrap();
        assert_eq!(
            dir.metadata("note.md").unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(dir.read("note.md").unwrap(), b"after");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn streamed_replacement_preserves_xattrs() {
        let (root, dir) = fixture();
        dir.write("note.md", b"before").unwrap();
        xattr::set(root.path().join("note.md"), "user.chan-save", b"attribute")
            .expect("test filesystem must support user xattrs");
        fs_ops::atomic_write_stream_in(
            &dir,
            Path::new("note.md"),
            AtomicWriteDestination::Replace,
            AtomicWriteKind::Text,
            8,
            true,
            fs_ops::Publication::Replace,
            |sink| sink.write_chunk(b"after"),
        )
        .unwrap();
        assert_eq!(
            xattr::get(root.path().join("note.md"), "user.chan-save").unwrap(),
            Some(b"attribute".to_vec())
        );
    }

    #[test]
    fn sidecar_stream_uses_reserved_names_and_retains_its_failure_contract() {
        let (root, dir) = fixture();
        let store =
            crate::sidecar_store::SidecarStore::open(root.path().to_path_buf(), root.path(), 64)
                .unwrap();
        store
            .write_atomic_stream("record.json", AtomicWriteKind::Bytes, |sink| {
                let names: Vec<_> = dir
                    .entries()
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                assert_eq!(names.len(), 1);
                assert!(names[0].to_str().unwrap().starts_with(".chan-write-new-"));
                sink.write_chunk(b"{}")
            })
            .unwrap();
        let result = store.write_atomic_stream("record.json", AtomicWriteKind::Bytes, |sink| {
            let names: Vec<_> = dir
                .entries()
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            let temporary: Vec<_> = names.iter().filter(|name| *name != "record.json").collect();
            assert_eq!(temporary.len(), 1);
            let name = temporary[0].to_str().unwrap();
            assert!(name.starts_with(".chan-write-"));
            assert!(!name.starts_with(".chan-write-new-"));
            sink.write_chunk(b"partial")?;
            Err(ChanError::Cancelled)
        });
        assert!(matches!(result, Err(ChanError::Cancelled)));
        assert_eq!(dir.read("record.json").unwrap(), b"{}");
        assert_eq!(dir.entries().unwrap().count(), 1);
    }
}

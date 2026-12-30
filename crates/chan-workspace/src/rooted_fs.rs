// Capability-rooted filesystem core: the open cap-std directory handle
// plus the root path, canonical form, and identity checks that every
// sandboxed user-path operation routes through.

use std::sync::{Arc, RwLock};

use crate::error::{ChanError, Result};
use crate::file_identity::{EntryKind3, FileJudgment, FileNumber, WrittenFile};
use crate::fs_ops::{self, map_cap_err, AtomicWriteKind, AtomicWriteSink};
use crate::move_volume::{same_domain, RawDomain};
use crate::workspace::{
    semantic_write_budget, BoundedFileReader, CopyOutcome, DirEntry, FileStat, TextReadEvent,
    WorkspacePath, WritableFile,
};

/// Whether an `io::Error` is the filesystem saying "gone" or "unreachable".
///
/// A network mount that has stalled, had its client killed, or been remounted
/// underneath us does not answer `ENOENT` -- it answers one of these. The
/// distinction is load-bearing: `ENOENT` is terminal and may tear a session
/// down, while these are transport failures that say nothing about whether
/// the content still exists, and must never be read as removal.
#[cfg(unix)]
fn is_transport_error(error: &std::io::Error) -> bool {
    // `ErrorKind` has no stable variant for most of these, so match the raw
    // errno. Anything not listed keeps its existing classification.
    let errno = error.raw_os_error();
    let is_transport = matches!(
        errno,
        Some(
            libc::ENOTCONN     // FUSE daemon gone: "Transport endpoint is not connected"
                | libc::ESTALE // handle invalidated by a remount / server restart
                | libc::EIO    // generic lower-layer failure
                | libc::ENODEV
                | libc::EHOSTDOWN
                | libc::EHOSTUNREACH
                | libc::ENETDOWN
                | libc::ENETUNREACH
                | libc::ETIMEDOUT
        )
    );
    // The shared set is POSIX or BSD-portable. `EREMOTEIO` is a Linux errno,
    // so only Linux adds it to the classification.
    #[cfg(target_os = "linux")]
    let is_transport = is_transport || errno == Some(libc::EREMOTEIO);
    is_transport
}

#[cfg(not(unix))]
fn is_transport_error(_error: &std::io::Error) -> bool {
    // These classifications are POSIX transport errnos. Windows reports
    // different Win32 codes, and classifying those requires separate evidence.
    // Leaving them unclassified preserves the platform's existing behavior.
    false
}

/// Map a root-level `io::Error` to the typed condition it represents:
/// absent (terminal) or unreachable (transient).
fn root_error(path: &std::path::Path, error: &std::io::Error) -> ChanError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ChanError::WorkspaceRootMissing(path.to_path_buf())
    } else if is_transport_error(error) {
        ChanError::RootUnavailable {
            path: path.to_path_buf(),
            reason: error.to_string(),
        }
    } else {
        ChanError::Io(error.to_string())
    }
}

/// The part of a rooted filesystem that a remount replaces.
///
/// The capability `Dir` is bound to the mount's kernel connection, not to its
/// path: when a FUSE client dies, every operation on the retained fd answers
/// `ENOTCONN` forever, and mounting a fresh client at the same path does not
/// revive it. So the handle, the canonical path it resolved to, and the unix
/// identity it was opened against move together and are replaceable as a unit
/// by [`RootedFs::revalidate`].
struct RootHandle {
    canon: std::path::PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
    /// The root directory's whole number, read from `dir` when it was
    /// opened; `None` where that read failed. It moves with the handle.
    number: Option<FileNumber>,
    dir: Arc<cap_std::fs::Dir>,
}

/// Per-owner listing policy: the workspace hides its top-level control
/// dirs and tolerates lossy names; a standalone owner shows everything
/// ordinary and skips names its strict-UTF-8 wire cannot carry. Neither
/// policy lists the atomic writer's reserved temporaries.
#[derive(Clone, Copy)]
pub(crate) struct ListPolicy {
    pub(crate) hide_internal_top_level: bool,
    pub(crate) skip_non_utf8: bool,
}

/// A one-level listing and the count of entries it skipped because they
/// could not be read ([`RootedFs::list_counted`]).
pub(crate) struct Listed {
    pub(crate) entries: Vec<DirEntry>,
    pub(crate) unread: usize,
}

/// How far a path of directories was walked from a root with no link
/// followed ([`RootedFs::pass_way`]): the directories passed, nearest the
/// root first, and why the walk ended. Each handle is held while the value
/// lives.
pub(crate) struct Way {
    pub(crate) passed: Vec<Passed>,
    pub(crate) end: WayEnd,
}

impl Way {
    /// The handle of the last directory the walk passed, or a clone of
    /// `root`, the handle the walk started from, where it passed none.
    /// Every other handle of the walk is dropped.
    pub(crate) fn into_last(self, root: &cap_std::fs::Dir) -> std::io::Result<cap_std::fs::Dir> {
        match self.passed.into_iter().next_back() {
            Some(last) => Ok(last.dir),
            None => root.try_clone(),
        }
    }
}

/// One directory a walk passed: the handle it was passed through, good for
/// names inside it and for its own metadata, and where its component ends
/// in the walked path, so that `&dirs[..upto]` is its root-relative path.
pub(crate) struct Passed {
    pub(crate) dir: cap_std::fs::Dir,
    pub(crate) upto: usize,
}

/// Why a walk of directories ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WayEnd {
    /// Every component is a directory and was passed.
    Whole,
    /// A component's name holds nothing; the ones before it were passed.
    Short,
    /// A component's name holds something that is not a directory, a link
    /// included, or no longer held the directory seen there when it was
    /// passed; the ones before it were passed.
    Blocked,
}

/// Crate-private capability-rooted filesystem core shared by `Workspace`
/// and future root-scoped owners: the display root, its canonical form and
/// unix identity, the cap-std directory handle every user-path operation
/// routes through, and the transfer ceiling that bounds opaque-byte writes.
pub(crate) struct RootedFs {
    /// Workspace root as registered; the display form used by errors and
    /// the live path re-checked by `ensure_root_available`.
    root_path: std::path::PathBuf,
    /// The replaceable half: the capability handle plus the canonical path and
    /// unix identity it was opened against.
    ///
    /// All filesystem ops on user-controllable paths route through the `Dir`
    /// so a mid-path symlink swap between path-resolution and the actual op
    /// cannot escape the sandbox: cap-std opens each path component with
    /// `O_NOFOLLOW` and refuses paths that walk outside the dir handle. The
    /// previous resolve_safe_strict + std::fs::op pair had a small TOCTOU
    /// window between the lexical sandbox check and the kernel-side path walk;
    /// cap-std closes it.
    ///
    /// Behind an `RwLock` because a remount must be able to swap the handle
    /// under concurrent readers ([`RootedFs::revalidate`]); the lock is taken
    /// for the length of an `Arc` clone, never across an IO call.
    root: RwLock<RootHandle>,
    /// Effective transfer ceiling inherited immutably from the owning Library.
    /// Kept separate from the current fixed transfer enforcement sites.
    transfer_max_bytes: u64,
}

impl RootedFs {
    /// Open the capability root at `root_path`: lstat shape check, ambient
    /// `Dir` open, canonical form, and unix identity capture.
    pub(crate) fn open(root_path: std::path::PathBuf, transfer_max_bytes: u64) -> Result<RootedFs> {
        // Defensive check: the registered path must still resolve to
        // a directory. A user (or another tool) could have replaced
        // the workspace directory with a symlink, file, or socket since
        // the registry entry was written, in which case our path
        // sandbox and per-op gates would still apply but the workspace
        // shape itself is no longer what the user signed up for.
        // `exists()` follows symlinks, so we use lstat here to catch
        // a "directory turned into a symlink" replacement.
        let root = Self::open_root_handle(&root_path)?;
        Ok(RootedFs {
            root_path,
            root: RwLock::new(root),
            transfer_max_bytes,
        })
    }

    /// Open one [`RootHandle`] for `root_path`: shape check, ambient `Dir`
    /// open, canonical form, and unix identity capture. Shared by the initial
    /// open and by [`revalidate`](Self::revalidate)'s re-open, so a refreshed
    /// handle is built through exactly the same gates as the original.
    fn open_root_handle(root_path: &std::path::Path) -> Result<RootHandle> {
        let meta = match std::fs::symlink_metadata(root_path) {
            Ok(m) => m,
            Err(e) => return Err(root_error(root_path, &e)),
        };
        let ft = meta.file_type();
        if !ft.is_dir() || ft.is_symlink() {
            return Err(ChanError::SpecialFile {
                kind: fs_ops::describe_file_kind(&ft).to_string(),
                path: root_path.to_path_buf(),
            });
        }
        let canon = match root_path.canonicalize() {
            Ok(path) => path,
            Err(error) => return Err(root_error(root_path, &error)),
        };
        let dir = cap_std::fs::Dir::open_ambient_dir(root_path, cap_std::ambient_authority())
            .map_err(|error| root_error(root_path, &error))?;
        #[cfg(unix)]
        let identity = {
            use cap_std::fs::MetadataExt as _;
            let opened = dir.dir_metadata().map_err(|e| root_error(root_path, &e))?;
            let identity = (opened.dev(), opened.ino());
            use std::os::unix::fs::MetadataExt as _;
            if identity != (meta.dev(), meta.ino()) {
                return Err(ChanError::WorkspaceRootMissing(root_path.to_path_buf()));
            }
            identity
        };
        // A read that fails leaves no number, and every proof that needs
        // the root's then fails.
        let number = {
            #[cfg(any(test, feature = "test-hooks"))]
            let _scope = crate::move_hooks::scoped(root_path, "");
            FileNumber::of_handle(&dir).ok()
        };
        Ok(RootHandle {
            canon,
            #[cfg(unix)]
            identity,
            number,
            dir: Arc::new(dir),
        })
    }

    /// Canonical form of the root as the live handle resolved it.
    fn canon(&self) -> std::path::PathBuf {
        self.root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .canon
            .clone()
    }

    /// Validate `rel` into a pure-`Component::Normal` path for the `Dir`.
    pub(crate) fn rel(&self, rel: &str) -> Result<std::path::PathBuf> {
        fs_ops::validate_rel(rel)
    }

    /// Resolve a workspace-relative rel to the (cap-std dir, validated
    /// PathBuf inside that dir) pair the IO helpers operate against.
    /// User-root paths resolve through the workspace-root `dir` handle.
    /// Sidecar drafts use their own capability root.
    pub(crate) fn resolve_io(
        &self,
        rel: &str,
    ) -> Result<(Arc<cap_std::fs::Dir>, std::path::PathBuf)> {
        let validated = fs_ops::validate_rel(rel)?;
        Ok((self.dir(), validated))
    }

    /// Re-open the capability handle when the mount underneath the root has
    /// been replaced, and report whether it was.
    ///
    /// A FUSE handle is bound to the mount's kernel connection: once that
    /// client dies every operation on the retained fd answers `ENOTCONN`
    /// forever, and mounting a fresh client at the same path does NOT revive
    /// it. Re-opening the workspace is not an option either -- this process
    /// still holds the per-workspace flock, so a second open is refused
    /// `WorkspaceAlreadyOpen`. So the handle is refreshed in place instead.
    ///
    /// A remount is adopted only when the root still canonicalizes to the same
    /// path AND its inode is unchanged while its device number moved: that is
    /// the signature of the same directory reached through a new mount. A
    /// changed inode means a DIFFERENT directory now occupies the path (the
    /// `rm -rf root && mkdir root` shape), which stays terminal
    /// [`ChanError::WorkspaceRootMissing`] -- chan must never silently adopt a
    /// recreated root.
    ///
    /// Returns `Ok(true)` when the handle was replaced, `Ok(false)` when the
    /// existing one is still good, and the typed root condition otherwise.
    pub(crate) fn revalidate(&self) -> Result<bool> {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::paths::root_stall::stall_point(&self.root_path);
        #[cfg(unix)]
        {
            let (current_canon, current_identity) = {
                let root = self.root.read().unwrap_or_else(|e| e.into_inner());
                (root.canon.clone(), root.identity)
            };
            let meta = match std::fs::symlink_metadata(&self.root_path) {
                Ok(meta) => meta,
                Err(error) => return Err(root_error(&self.root_path, &error)),
            };
            use std::os::unix::fs::MetadataExt as _;
            let live_identity = (meta.dev(), meta.ino());
            if live_identity == current_identity {
                // Same mount, same directory. The handle may still be dead if
                // the connection was aborted without the mount going away, so
                // prove it with a cheap op before declaring the root healthy.
                return match self.dir().dir_metadata() {
                    Ok(_) => Ok(false),
                    Err(error) if is_transport_error(&error) => Err(ChanError::RootUnavailable {
                        path: self.root_path.clone(),
                        reason: error.to_string(),
                    }),
                    Err(error) => Err(root_error(&self.root_path, &error)),
                };
            }
            let live_canon = match self.root_path.canonicalize() {
                Ok(path) => path,
                Err(error) => return Err(root_error(&self.root_path, &error)),
            };
            let remounted = live_canon == current_canon && live_identity.1 == current_identity.1;
            if !remounted {
                return Err(ChanError::WorkspaceRootMissing(self.root_path.clone()));
            }
            let refreshed = Self::open_root_handle(&self.root_path)?;
            tracing::warn!(
                root = %self.root_path.display(),
                from_dev = current_identity.0,
                to_dev = refreshed.identity.0,
                "workspace root was remounted; refreshing the capability handle in place",
            );
            *self.root.write().unwrap_or_else(|e| e.into_inner()) = refreshed;
            Ok(true)
        }
        #[cfg(not(unix))]
        {
            match self.dir().dir_metadata() {
                Ok(_) => Ok(false),
                Err(error) => Err(root_error(&self.root_path, &error)),
            }
        }
    }

    /// Map a public chan path to the real host path under the root.
    pub(crate) fn resolve_physical_path(&self, rel: &str) -> Result<std::path::PathBuf> {
        let trimmed = rel.trim_matches('/');
        if trimmed.is_empty() || trimmed == "." {
            return Ok(self.canon());
        }
        fs_ops::resolve_safe_strict_canon(self.root(), &self.canon(), trimmed)
    }

    /// Map a public chan path to an existing real directory.
    pub(crate) fn resolve_physical_dir(&self, rel: &str) -> Result<std::path::PathBuf> {
        let abs = self.resolve_physical_path(rel)?;
        let meta = std::fs::metadata(&abs).map_err(ChanError::from)?;
        if !meta.is_dir() {
            return Err(ChanError::Io("path is not a directory".into()));
        }
        Ok(abs)
    }

    /// Map a host path back into chan's public namespace when in-root.
    pub(crate) fn physical_path_to_virtual(&self, path: &std::path::Path) -> Option<String> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let canon = self.canon();
        if path == canon {
            return Some(String::new());
        }
        if let Ok(rel) = path.strip_prefix(&canon) {
            return Some(fs_ops::rel_path_text(rel));
        }
        None
    }

    /// Root directory as registered.
    pub(crate) fn root(&self) -> &std::path::Path {
        &self.root_path
    }

    /// Effective ceiling for opaque-byte writes.
    pub(crate) fn transfer_max_bytes(&self) -> u64 {
        self.transfer_max_bytes
    }

    /// Verify that the root path still resolves to the opened directory.
    ///
    /// Three outcomes, deliberately kept apart. `Ok` is a healthy root.
    /// [`ChanError::WorkspaceRootMissing`] is terminal: the directory is gone
    /// or a different one now occupies the path. [`ChanError::RootUnavailable`]
    /// is transient: the mount is unreachable and says nothing about whether
    /// the content survives, so callers hold their state instead of tearing it
    /// down. A root that was merely REMOUNTED is none of the three -- it is
    /// adopted in place by [`revalidate`](Self::revalidate) and reads `Ok`.
    pub(crate) fn ensure_root_available(&self) -> Result<()> {
        let meta = match std::fs::symlink_metadata(&self.root_path) {
            Ok(meta) => meta,
            Err(error) => return Err(root_error(&self.root_path, &error)),
        };
        let file_type = meta.file_type();
        if !file_type.is_dir() || file_type.is_symlink() {
            return Err(ChanError::SpecialFile {
                kind: fs_ops::describe_file_kind(&file_type).to_string(),
                path: self.root_path.clone(),
            });
        }
        let live_canon = match self.root_path.canonicalize() {
            Ok(path) => path,
            Err(error) => return Err(root_error(&self.root_path, &error)),
        };
        if live_canon != self.canon() {
            return Err(ChanError::WorkspaceRootMissing(self.root_path.clone()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let identity = self.root.read().unwrap_or_else(|e| e.into_inner()).identity;
            if (meta.dev(), meta.ino()) != identity {
                // Either a remount (adopt it) or a different directory at the
                // same path (terminal). `revalidate` owns that distinction.
                self.revalidate()?;
            }
        }
        Ok(())
    }

    /// The root a [`fs_ops::climb`] from a directory under it stops at: the
    /// device and inode this root keeps and
    /// [`ensure_root_available`](Self::ensure_root_available) compares, as
    /// the root handle holds them now. Off Unix it carries nothing.
    pub(crate) fn climb_top(&self) -> fs_ops::ClimbTop {
        #[cfg(unix)]
        let (dev, ino) = self.root.read().unwrap_or_else(|e| e.into_inner()).identity;
        fs_ops::ClimbTop {
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        }
    }

    /// Canonical root as the live handle resolved it. Owned rather than
    /// borrowed: a remount can replace it, so there is no stable reference
    /// to hand out.
    pub(crate) fn canonical_root(&self) -> std::path::PathBuf {
        self.canon()
    }

    /// Capability handle to the root; sandboxed relative ops go through it.
    /// Cloned out under the lock so no IO call ever runs while the lock is
    /// held and a concurrent [`revalidate`](Self::revalidate) is never blocked
    /// behind a slow read.
    pub(crate) fn dir(&self) -> Arc<cap_std::fs::Dir> {
        Arc::clone(&self.root.read().unwrap_or_else(|e| e.into_inner()).dir)
    }

    /// Walk from `root` through each directory of `dirs`, by its exact
    /// spelling and with no link followed, and answer how far the path
    /// exists ([`Way`]). `dirs` is a root-relative path of directories as
    /// [`fs_ops::rel_path_text`] spells a validated path: components joined
    /// by one `/`, the empty string for the root itself, which passes
    /// nothing. Each component is looked at by its name
    /// ([`crate::file_identity::dir_at`]) and then passed through as the
    /// directory that look saw ([`crate::file_identity::pass_dir_at`]), so
    /// no handle is of another directory than the one its name held. An
    /// error other than a missing name is the walk's own, and names the
    /// step and the root-relative path of the component it failed at.
    /// Nothing is listed, synced or changed.
    pub(crate) fn pass_way(&self, root: &cap_std::fs::Dir, dirs: &str) -> std::io::Result<Way> {
        use crate::file_identity::{dir_at, pass_dir_at};
        let mut passed: Vec<Passed> = Vec::new();
        let mut start = 0;
        while start < dirs.len() {
            let upto = dirs[start..]
                .find('/')
                .map_or(dirs.len(), |slash| start + slash);
            let name = std::ffi::OsStr::new(&dirs[start..upto]);
            let at = passed.last().map_or(root, |last| &last.dir);
            let failed = |doing: &str, error: std::io::Error| {
                let at = &dirs[..upto];
                std::io::Error::new(error.kind(), format!("{doing} the folder {at}: {error}"))
            };
            let end = match dir_at(at, name) {
                Ok(Some(node)) => {
                    let opened = pass_dir_at(at, name, node);
                    match opened.map_err(|error| failed("passing through", error))? {
                        Some(dir) => {
                            passed.push(Passed { dir, upto });
                            start = upto + 1;
                            continue;
                        }
                        None => WayEnd::Blocked,
                    }
                }
                Ok(None) => WayEnd::Blocked,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => WayEnd::Short,
                Err(error) => return Err(failed("looking at", error)),
            };
            return Ok(Way { passed, end });
        }
        Ok(Way {
            passed,
            end: WayEnd::Whole,
        })
    }

    /// Read where the entry at `rel` lives ([`RawDomain`]) from `handle`, a
    /// handle open on that entry: a directory's traversal handle, or one a
    /// file or a directory was opened with for its metadata or its bytes.
    /// `rel` is the entry's root-relative path, the empty string for the
    /// root. Every read of a domain under this root is made here, so a test
    /// build has one place to fail the read, replace it, or relabel it
    /// (`move_hooks`). The read itself is
    /// [`crate::move_volume::read_domain`]'s: it asks the system about the
    /// handle and looks at no name under this root.
    pub(crate) fn domain_at(
        &self,
        rel: &str,
        handle: &impl crate::file_identity::Opened,
    ) -> std::io::Result<RawDomain> {
        move_point!(self.root(), rel, DomainRead)?;
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(fed) = crate::move_hooks::fed_domain(self.root(), rel) {
            return Ok(fed);
        }
        let read = crate::move_volume::read_domain(handle)?;
        #[cfg(any(test, feature = "test-hooks"))]
        let read = crate::move_hooks::relabelled(self.root(), read);
        Ok(read)
    }

    /// Make one read of the file number of the entry at `rel`, the
    /// root-relative path of what `read` reads and the empty string for the
    /// root: `read` holds the reader's call. Every read of a number under
    /// this root is made here, so a test build has one place to fail the
    /// read and one key, this root and `rel`, to replace what it answers
    /// by (`move_hooks`). Two readers called in one `read` answer for the
    /// one entry.
    pub(crate) fn number_at<T>(
        &self,
        rel: &str,
        read: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        #[cfg(any(test, feature = "test-hooks"))]
        let _scope = crate::move_hooks::scoped(self.root(), rel);
        move_point!(self.root(), rel, NumberRead)?;
        read()
    }

    /// The root directory's whole number as it was read from the root
    /// handle when that was opened, at this value's open or at the last
    /// remount [`revalidate`](Self::revalidate) adopted; `None` where the
    /// read failed.
    pub(crate) fn root_number(&self) -> Option<FileNumber> {
        self.root.read().unwrap_or_else(|e| e.into_inner()).number
    }

    /// The root handle with the number kept from its own open
    /// ([`dir`](Self::dir), [`root_number`](Self::root_number)), taken
    /// together, so that the number is that handle's whatever remount is
    /// adopted meanwhile.
    pub(crate) fn root_held(&self) -> (Arc<cap_std::fs::Dir>, Option<FileNumber>) {
        let root = self.root.read().unwrap_or_else(|e| e.into_inner());
        (Arc::clone(&root.dir), root.number)
    }

    /// Check that the path this root is registered at still holds the
    /// directory that was opened, for a caller about to rely on what it
    /// finds under the root handle.
    /// [`ensure_root_available`](Self::ensure_root_available) comes first,
    /// its errors answered as they are. Then the path's whole number, read
    /// now with no link followed at its last component, must be the one
    /// read from the root handle at its open
    /// ([`root_number`](Self::root_number)): another number, anything there
    /// that is not a directory, and nothing there are
    /// [`ChanError::WorkspaceRootMissing`]. A read that fails, and a root
    /// that kept no number, are errors as well, never `Ok`.
    pub(crate) fn root_stands(&self) -> Result<()> {
        self.ensure_root_available()?;
        // Classified as every root error is, and named for this check.
        let failed = |error: std::io::Error| match root_error(&self.root_path, &error) {
            ChanError::Io(said) => ChanError::Io(format!(
                "checking that {} is still the workspace root: {said}",
                self.root_path.display()
            )),
            classified => classified,
        };
        move_point!(self.root(), "", ObserveRootCheck).map_err(failed)?;
        let Some(kept) = self.root_number() else {
            return Err(failed(std::io::Error::other(
                "it answered no file number when it was opened",
            )));
        };
        let named = match self.number_at("", || FileNumber::at_path(self.root())) {
            Ok(named) => named,
            Err(error) => return Err(failed(error)),
        };
        match named {
            Some((named, EntryKind3::Directory)) if named == kept => Ok(()),
            _ => Err(ChanError::WorkspaceRootMissing(self.root_path.clone())),
        }
    }

    /// The whole number of one directory a walk passed, proved twice over:
    /// `name` in `at`, looked at with no link followed, must hold a
    /// directory, and `passed`, the handle the walk passed it through, must
    /// answer the same number. `rel` is the directory's root-relative path.
    /// `Ok(None)` is a name that holds no directory any more; a name and a
    /// handle that answer two numbers are an error. Both reads are one
    /// [`number_at`](Self::number_at) call, so they answer for the one
    /// entry.
    fn passed_number(
        &self,
        rel: &str,
        at: &cap_std::fs::Dir,
        name: &std::ffi::OsStr,
        passed: &cap_std::fs::Dir,
    ) -> std::io::Result<Option<FileNumber>> {
        self.number_at(rel, || {
            let Some((named, EntryKind3::Directory)) = FileNumber::at(at, name)? else {
                return Ok(None);
            };
            if FileNumber::of_handle(passed)? != named {
                return Err(std::io::Error::other(format!(
                    "the folder {rel} was replaced while it was passed through"
                )));
            }
            Ok(Some(named))
        })
    }

    /// The whole number of the directory the open handle `dir` holds, read
    /// from the handle itself. `rel` is the directory's root-relative path,
    /// the empty string for the root: the read is one
    /// [`number_at`](Self::number_at) call for it.
    pub(crate) fn dir_number(
        &self,
        rel: &str,
        dir: &cap_std::fs::Dir,
    ) -> std::io::Result<FileNumber> {
        self.number_at(rel, || FileNumber::of_handle(dir))
    }

    /// Open the folder at `rel`, a root-relative path of directories as
    /// [`pass_way`](Self::pass_way) takes one, the empty string for the
    /// root: walked from the root handle by each name's exact spelling with
    /// no link followed, and answered as a handle that can be listed and
    /// synced, with the folder's whole number read from that handle
    /// ([`dir_number`](Self::dir_number)). The handle is of the very
    /// directory the walk passed through: where the walk's own handle can
    /// only be searched, the folder is opened again by its name and kept
    /// only as that directory ([`crate::file_identity::open_dir_at`]).
    /// `Ok(None)` is a path that does not lead to a folder so: a name on
    /// the way that holds nothing, a link or anything but a directory, and
    /// a folder replaced while it was walked. Every other handle of the
    /// walk is dropped. Nothing is listed, synced or changed.
    pub(crate) fn open_folder_exact(
        &self,
        rel: &str,
    ) -> std::io::Result<Option<(cap_std::fs::Dir, FileNumber)>> {
        let root = self.dir();
        let way = self.pass_way(&root, rel)?;
        if way.end != WayEnd::Whole {
            return Ok(None);
        }
        let mut passed = way.passed;
        let folder = match passed.pop() {
            None => root.try_clone()?,
            #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
            Some(last) => {
                let at = passed.last().map_or(&*root, |above| &above.dir);
                let name = rel.rsplit('/').next().unwrap_or(rel);
                let node = crate::file_identity::dir_node(&last.dir)?;
                let opened =
                    crate::file_identity::open_dir_at(at, std::ffi::OsStr::new(name), node)?;
                match opened {
                    Some(folder) => folder,
                    None => return Ok(None),
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
            Some(last) => last.dir,
        };
        let number = self.dir_number(rel, &folder)?;
        Ok(Some((folder, number)))
    }

    /// Look at the private name of a move at `rel`, its root-relative path
    /// as the move's record names it: the folder that holds it is walked to
    /// from the root by each name's exact spelling with no link followed
    /// ([`open_folder_exact`](Self::open_folder_exact)), and the name is
    /// looked up in that folder with no link followed, as the volume
    /// matches names ([`crate::move_private::look_named`]): on a volume
    /// that folds case, an entry under another spelling of the name answers
    /// for it. The folder's number is answered with what the name holds,
    /// the entry's number and kind where it holds one, and nothing is
    /// judged of either: no folder is taken for the one a record seals here,
    /// and no entry for the one a record moves or witnesses. Nothing is
    /// changed, synced or kept open.
    pub(crate) fn look_private(&self, rel: &str) -> PrivateLook {
        let failed = |error: std::io::Error| {
            let context = format!("looking at the private name {rel}");
            PrivateLook::Unobserved(ChanError::io_with_context(error, context))
        };
        if let Err(error) = move_point!(self.root(), rel, PrivateLook) {
            return failed(error);
        }
        let (parent, number) = match self.open_folder_exact(crate::move_private::folder_of(rel)) {
            Ok(Some(opened)) => opened,
            Ok(None) => return PrivateLook::NoParent,
            Err(error) => return failed(error),
        };
        let at = crate::move_private::NameAt {
            fs: self,
            parent: &parent,
            rel,
        };
        match crate::move_private::look_named(&at) {
            Ok(None) => PrivateLook::Absent { parent: number },
            Ok(Some((entry, kind))) => PrivateLook::Occupied {
                parent: number,
                number: entry,
                kind,
            },
            Err(error) => failed(error),
        }
    }

    /// Classify a path through the sandbox; a missing leaf is a value.
    pub(crate) fn classify_workspace_path(&self, rel: &str) -> Result<WorkspacePath> {
        let rel_path = self.rel(rel)?;
        let metadata = match self.dir().symlink_metadata(&rel_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(WorkspacePath::Missing);
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };
        let file_type = metadata.file_type();
        let stat = file_stat_from_cap(&metadata);
        if file_type.is_file() && !file_type.is_symlink() {
            return Ok(WorkspacePath::Regular(stat));
        }
        if file_type.is_dir() {
            return Ok(WorkspacePath::Directory(stat));
        }
        Ok(WorkspacePath::Special(path_kind_cap(&file_type)))
    }

    /// Strict write preflight: regular writable target, parents created.
    pub(crate) fn ensure_writable(&self, rel: &str) -> Result<WritableFile> {
        let (rel_path, writable) = self.writable_name(rel)?;
        self.prepare_folder(&rel_path)?;
        Ok(writable)
    }

    /// The look of [`ensure_writable`](Self::ensure_writable), which makes
    /// nothing: the root, then the target, a writable regular file or none.
    fn writable_name(&self, rel: &str) -> Result<(std::path::PathBuf, WritableFile)> {
        // A capability directory can outlive an unlinked workspace path on
        // Unix. Never preflight or create parents inside that unreachable
        // directory: callers need a typed root-loss error instead.
        self.ensure_root_available()?;
        let rel_path = self.rel(rel)?;
        let stat = match self.dir().symlink_metadata(&rel_path) {
            Ok(metadata) => Some(writable_target_stat(&metadata, &rel_path)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };
        Ok((rel_path, WritableFile { stat }))
    }

    /// The create-side twin of [`ensure_writable`](Self::ensure_writable):
    /// the root is checked first, then any entry at `rel` (a regular file,
    /// a read-only one, a directory, a symlink, a special file) is
    /// `PathAlreadyExists(rel)`, since a create replaces nothing and the
    /// kind of what took the name is no reason to answer otherwise. Only a
    /// free name is then held to the editable-text gate of a `kind` write,
    /// so a taken name is reported as taken whatever it holds, and a free
    /// name that passes has its folders made and probed as there.
    pub(crate) fn ensure_creatable(&self, rel: &str, kind: AtomicWriteKind) -> Result<()> {
        let rel_path = self.creatable_name(rel, kind)?;
        self.prepare_folder(&rel_path)
    }

    /// The look of [`ensure_creatable`](Self::ensure_creatable), which
    /// makes nothing: the root, then the name, which must be free, then the
    /// editable-text gate of a `kind` write.
    fn creatable_name(&self, rel: &str, kind: AtomicWriteKind) -> Result<std::path::PathBuf> {
        self.ensure_root_available()?;
        let rel_path = self.rel(rel)?;
        match self.dir().symlink_metadata(&rel_path) {
            Ok(_) => return Err(ChanError::PathAlreadyExists(rel.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        if kind == AtomicWriteKind::Text && !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        Ok(rel_path)
    }

    /// Make the folders above `rel_path` and prove a temporary can be made
    /// in the last one: it is not read-only and takes an exclusive create.
    fn prepare_folder(&self, rel_path: &std::path::Path) -> Result<()> {
        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                self.dir()
                    .create_dir_all(parent)
                    .map_err(|error| map_cap_err(error, rel_path))?;
            }
        }
        let target_dir = self.writable_folder(rel_path)?;
        let probe =
            fs_ops::AtomicWriteTemp::new(&*target_dir, fs_ops::AtomicWriteDestination::Replace)
                .map_err(|error| map_cap_err(error, rel_path))?;
        probe
            .close()
            .map_err(|error| map_cap_err(error, rel_path))?;
        Ok(())
    }

    /// A reader can inspect permissions without creating the destination
    /// directory or putting a temporary in it for the watcher to observe.
    fn writable_folder(&self, rel_path: &std::path::Path) -> Result<Arc<cap_std::fs::Dir>> {
        let parent = rel_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let target_dir = match parent {
            Some(parent) => Arc::new(
                self.dir()
                    .open_dir(parent)
                    .map_err(|error| map_cap_err(error, rel_path))?,
            ),
            None => self.dir(),
        };
        refuse_read_only_folder(&target_dir, rel_path)?;
        Ok(target_dir)
    }

    pub(crate) fn writable_hint(&self, rel: &str) -> Result<()> {
        self.writable_target(rel)?;
        self.writable_folder(&self.rel(rel)?)?;
        Ok(())
    }

    /// The file a write at `rel` would replace, judged as
    /// [`ensure_writable`](Self::ensure_writable) judges its target, by a
    /// look that makes nothing: a writable regular file, or none where no
    /// entry is at the path, a folder on the way missing or a file where a
    /// folder was included. A special file or a read-only one refuses as
    /// there; the folder's own writability is not probed.
    pub(crate) fn writable_target(&self, rel: &str) -> Result<WritableFile> {
        self.ensure_root_available()?;
        let rel_path = self.rel(rel)?;
        let stat = match self.dir().symlink_metadata(&rel_path) {
            Ok(metadata) => Some(writable_target_stat(&metadata, &rel_path)?),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };
        Ok(WritableFile { stat })
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream) up to its
    /// publication: the same gates and budget, the body streamed into a
    /// temporary beside the target, which
    /// [`commit_staged`](Self::commit_staged) publishes later, on any
    /// thread, or a drop removes.
    pub(crate) fn stage_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        if kind == AtomicWriteKind::Text && !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let writable = self.ensure_writable(rel)?;
        let destination = if writable.stat.is_some() {
            fs_ops::AtomicWriteDestination::Replace
        } else {
            fs_ops::AtomicWriteDestination::Create
        };
        let existing_size = writable.stat.as_ref().map(|stat| stat.size);
        self.stage_stream(rel, kind, destination, existing_size, feed)
    }

    /// [`stage_atomic_stream`](Self::stage_atomic_stream) for a file that
    /// must not exist yet: preflighted by
    /// [`ensure_creatable`](Self::ensure_creatable), so any entry at `rel`
    /// is `PathAlreadyExists(rel)` before the body streams, and held to the
    /// budget of a new file. Its commit is
    /// [`commit_staged`](Self::commit_staged) with
    /// [`fs_ops::Publication::CreateNew`].
    pub(crate) fn stage_create_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.ensure_creatable(rel, kind)?;
        self.stage_stream(
            rel,
            kind,
            fs_ops::AtomicWriteDestination::Create,
            None,
            feed,
        )
    }

    fn stage_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        destination: fs_ops::AtomicWriteDestination,
        existing_size: Option<u64>,
        feed: F,
    ) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let policy = self.write_policy(rel, kind, existing_size);
        let (dir, rel_path) = self.resolve_io(rel)?;
        fs_ops::stage_atomic_stream_in(
            &dir,
            &rel_path,
            destination,
            kind,
            policy.limit,
            policy.validate_utf8,
            feed,
        )
        .map(|stream| StagedWrite {
            rel: rel.to_string(),
            stream,
        })
        .map_err(|error| self.write_failed(rel, &policy, error))
    }

    /// Open a stage of [`stage_atomic_stream`](Self::stage_atomic_stream)'s
    /// write, which may replace, in the folder `rel` names, which must
    /// exist: the same gates, budget, UTF-8 policy and judgment of the
    /// target, then the folder opened once ([`existing_folder`]), a missing
    /// one being [`ChanError::NotFound`] with nothing made, and a read-only
    /// one refused as the preflight refuses it. No folder is made, on the
    /// way or as a probe temporary in the folder: the stage's own temporary
    /// is made there now, and shows the folder takes one. Nothing is fed
    /// ([`feed_stage`](Self::feed_stage)).
    pub(crate) fn open_stage_in_existing(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
    ) -> Result<OpenStage> {
        if kind == AtomicWriteKind::Text && !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (rel_path, writable) = self.writable_name(rel)?;
        let destination = if writable.stat.is_some() {
            fs_ops::AtomicWriteDestination::Replace
        } else {
            fs_ops::AtomicWriteDestination::Create
        };
        let existing_size = writable.stat.as_ref().map(|stat| stat.size);
        self.open_stage_into(rel, &rel_path, kind, destination, existing_size)
    }

    /// [`open_stage_in_existing`](Self::open_stage_in_existing) for
    /// [`stage_create_stream`](Self::stage_create_stream)'s write, which
    /// must find no entry: the name's look and the editable-text gate of
    /// the create come first ([`creatable_name`](Self::creatable_name)),
    /// and the budget is a new file's.
    pub(crate) fn open_create_stage_in_existing(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
    ) -> Result<OpenStage> {
        let rel_path = self.creatable_name(rel, kind)?;
        self.open_stage_into(
            rel,
            &rel_path,
            kind,
            fs_ops::AtomicWriteDestination::Create,
            None,
        )
    }

    /// Open the folder `rel_path` names, which must exist, refuse it where
    /// it is read-only, and make the stage's temporary in it, under the
    /// budget and UTF-8 policy of a write over `existing_size` bytes.
    fn open_stage_into(
        &self,
        rel: &str,
        rel_path: &std::path::Path,
        kind: AtomicWriteKind,
        destination: fs_ops::AtomicWriteDestination,
        existing_size: Option<u64>,
    ) -> Result<OpenStage> {
        let folder = existing_folder(&self.dir(), rel_path)?;
        refuse_read_only_folder(&folder, rel_path)?;
        let policy = self.write_policy(rel, kind, existing_size);
        let stream = fs_ops::open_stage_in(folder, rel_path, destination)
            .map_err(|error| self.write_failed(rel, &policy, error))?;
        Ok(OpenStage {
            rel: rel.to_string(),
            kind,
            policy,
            stream,
        })
    }

    /// Stream `feed` into the temporary of `open`, under the budget and
    /// UTF-8 policy fixed when it opened, and answer the staged write, as
    /// [`stage_atomic_stream`](Self::stage_atomic_stream) answers it. The
    /// root is checked first. A feed that fails removes the temporary and
    /// answers as a failed staging answers.
    pub(crate) fn feed_stage<F>(&self, open: OpenStage, feed: F) -> Result<StagedWrite>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.ensure_root_available()?;
        let OpenStage {
            rel,
            kind,
            policy,
            stream,
        } = open;
        match stream.feed(kind, policy.limit, policy.validate_utf8, feed) {
            Ok(stream) => Ok(StagedWrite { rel, stream }),
            Err(error) => Err(self.write_failed(&rel, &policy, error)),
        }
    }

    /// Sync the temporary `staged` holds ahead of its commit, readied for
    /// the commit `ahead` names ([`fs_ops::StagedStream::sync_ahead`]). The
    /// root is checked first; a sync that fails answers the root's loss
    /// where the root is lost, and its own error otherwise.
    pub(crate) fn sync_staged(
        &self,
        staged: &mut StagedWrite,
        ahead: fs_ops::Ahead<'_>,
    ) -> Result<()> {
        self.ensure_root_available()?;
        staged
            .stream
            .sync_ahead(ahead)
            .map_err(|error| match self.ensure_root_available() {
                Err(lost) => lost,
                Ok(()) => error,
            })
    }

    /// Whether the folder `staged` was made in is the folder its path names
    /// now, as its commit judges it, by a look that makes no folder.
    pub(crate) fn staged_folder_is_named(&self, staged: &StagedWrite) -> Result<bool> {
        let (dir, _) = self.resolve_io(&staged.rel)?;
        staged.stream.folder_is_named_in(&dir)
    }

    /// Publish a write [`stage_atomic_stream`](Self::stage_atomic_stream)
    /// staged, and stat the file it became, as
    /// [`write_atomic_stream`](Self::write_atomic_stream) ends, only into the
    /// folder its path names when it publishes, looked at after the body is
    /// synced and after the `judged_publish_hooks` hook of the target runs,
    /// and only while the root path still names the root the commit goes
    /// through. A folder moved or replaced since the body was staged
    /// publishes nothing, neither where the folder went nor at the path: the
    /// write conflict, naming the time of the file at the path now, since
    /// the path no longer names the file the body was staged beside. A root
    /// moved or replaced publishes nothing either, and the write answers
    /// what [`ensure_root_available`](Self::ensure_root_available) says of
    /// the root. A
    /// [`fs_ops::Publication::CreateOnly`] commit is that conflict too where
    /// an entry has the file's name by its rename; a
    /// [`fs_ops::Publication::CreateNew`] commit is `PathAlreadyExists`
    /// there.
    pub(crate) fn commit_staged(
        &self,
        staged: StagedWrite,
        publication: fs_ops::Publication,
    ) -> Result<FileStat> {
        let StagedWrite { rel, stream } = staged;
        let (dir, _) = self.resolve_io(&rel)?;
        let committed = stream.commit_in(&dir, publication, &self.publish_point(&rel));
        self.settle_commit(&rel, committed)
    }

    /// [`commit_staged`](Self::commit_staged), reporting what it published
    /// ([`fs_ops::Committed`]) in place of a bare stat: once the publication
    /// call returned success, the folder's sync, the root's check and one
    /// look at the name ([`written_look`](Self::written_look)) answer
    /// [`fs_ops::Committed::Written`] where each passed and
    /// [`fs_ops::Committed::Unconfirmed`] with the first failure otherwise.
    /// A failure before the publication call, a refused create included, is
    /// [`fs_ops::Published::No`], and a publication call that failed
    /// [`fs_ops::Published::Unknown`]; a commit that published nothing
    /// answers the root's loss, where the root is lost, and the write
    /// conflict otherwise, as `commit_staged` does.
    pub(crate) fn commit_staged_reported(
        &self,
        staged: StagedWrite,
        publication: fs_ops::Publication,
    ) -> std::result::Result<fs_ops::Committed, fs_ops::WriteFailure> {
        let StagedWrite { rel, stream } = staged;
        let (dir, _) = self.resolve_io(&rel).map_err(fs_ops::WriteFailure::none)?;
        let committed = stream.commit_in_reported(&dir, publication, &self.publish_point(&rel));
        self.settle_committed(&rel, committed)
    }

    /// [`commit_staged`](Self::commit_staged) for a replace judged before
    /// its body streamed: the body replaces the file only while the path
    /// still names the file `judgment` saw, unwritten (the same file, the
    /// same length and modification time), looked at after the body is
    /// synced and after the `judged_publish_hooks` hook of the target
    /// runs. Anything else at the path, the name gone included, is kept and
    /// the write is [`ChanError::WriteConflict`] naming the time of the
    /// regular file at the path now, if one is; the temporary is removed.
    pub(crate) fn commit_staged_judged(
        &self,
        staged: StagedWrite,
        judgment: FileJudgment,
    ) -> Result<FileStat> {
        let StagedWrite { rel, stream } = staged;
        let (dir, _) = self.resolve_io(&rel)?;
        let committed = stream.commit_judged_in(&dir, judgment, &self.publish_point(&rel));
        self.settle_commit(&rel, committed)
    }

    /// The body `staged` holds, as text, read from its start through the
    /// temporary's own handle and never by the path: at most `limit` bytes,
    /// more being [`ChanError::WriteTooLarge`], and bytes that are not UTF-8
    /// [`ChanError::NonUtf8EditableText`], as a body bound for an editable
    /// text file that is not UTF-8 is refused. The staged write is left as
    /// it was, for a later publication.
    pub(crate) fn read_staged_text(&self, staged: &StagedWrite, limit: u64) -> Result<String> {
        let bytes = staged.stream.read_body(limit)?;
        String::from_utf8(bytes).map_err(|_| non_utf8_editable_text(&staged.rel))
    }

    /// Publish `text` over the file `judgment` judged, from the temporary
    /// `staged` made: the checks of
    /// [`write_text_if_unchanged_reported`](Self::write_text_if_unchanged_reported)
    /// on its text (an editable-text name, the text budget of a write over
    /// the judged file's length) come first, then the temporary is emptied
    /// and holds `text`, takes the judged file's mode and attributes, is
    /// synced, and replaces the file only in the folder it was made in while
    /// the root and that folder are still named and the path names the
    /// judged file, unwritten, at the publication; the folder and each
    /// directory above it up to the root are synced after. Success answers
    /// the file's stat. A failure carries its error and whether the name may
    /// hold the text: [`fs_ops::Published::No`] for every failure before the
    /// publication call (the checks; the temporary's write and sync; a root
    /// or folder no longer named and a target that is not the judged file,
    /// each [`ChanError::WriteConflict`] where the root still answers and
    /// the root's loss where it is lost), and [`fs_ops::Published::Unknown`]
    /// for a failed publication call and everything after it. The temporary
    /// is removed on every failure.
    pub(crate) fn publish_staged_text_judged(
        &self,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        self.publish_staged_text_judged_as(
            staged,
            judgment,
            text,
            fs_ops::Durability::ToTop(self.climb_top()),
        )
    }

    /// [`publish_staged_text_judged`](Self::publish_staged_text_judged),
    /// with `durability` saying what is synced after the file's folder.
    pub(crate) fn publish_staged_text_judged_as(
        &self,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
        durability: fs_ops::Durability,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        self.judged_text_gates(&staged.rel, &judgment, text)?;
        self.publish_text_judged(staged, judgment, text, durability)
    }

    /// [`publish_staged_text_judged`](Self::publish_staged_text_judged),
    /// answering beside the file's stat the whole number of the file the
    /// name holds once the publication and its syncs are done, where that
    /// file is proved to be the one this call published
    /// ([`publish_text_judged_numbered`](Self::publish_text_judged_numbered)).
    pub(crate) fn publish_staged_text_judged_numbered(
        &self,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<(FileStat, Option<FileNumber>), fs_ops::WriteFailure> {
        self.judged_text_gates(&staged.rel, &judgment, text)?;
        self.publish_text_judged_numbered(
            staged,
            judgment,
            text,
            fs_ops::Durability::ToTop(self.climb_top()),
        )
    }

    /// The answer of a staged write's commit, `committed` being whether its
    /// root and folder were still named and it published: a commit that
    /// published nothing answers the root's loss first, where the root is
    /// lost, and the write conflict otherwise.
    fn settle_commit(&self, rel: &str, committed: Result<bool>) -> Result<FileStat> {
        self.settle(rel, committed)?;
        self.stat(rel)
    }

    /// The answer of a write of `rel`, `published` being whether its root
    /// and folder were still named and it published or made its entry:
    /// the root's loss first, where the root is lost; then the write's own
    /// error, or the write conflict naming the time of the file at the path
    /// now for a write that published nothing.
    fn settle(&self, rel: &str, published: Result<bool>) -> Result<()> {
        let failed = match published {
            Ok(true) => return self.ensure_root_available(),
            Ok(false) => None,
            Err(error) => Some(error),
        };
        self.ensure_root_available()?;
        Err(failed.unwrap_or_else(|| ChanError::WriteConflict {
            current_mtime_ns: self.stat(rel).ok().and_then(|stat| stat.mtime_ns),
        }))
    }

    /// [`settle_commit`](Self::settle_commit) for a publication that
    /// reports whether it published: once it published, the root's check
    /// and the file's stat are failures after the publication call
    /// ([`fs_ops::Published::Unknown`]); one that published nothing answers
    /// the root's loss where the root is lost and the write conflict
    /// otherwise, [`fs_ops::Published::No`]; a failure keeps its status and
    /// answers the root's loss first.
    fn settle_reported(
        &self,
        rel: &str,
        published: std::result::Result<bool, fs_ops::WriteFailure>,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        use fs_ops::WriteFailure;
        match published {
            Ok(true) => {
                self.ensure_root_available()
                    .map_err(WriteFailure::unknown)?;
                self.stat(rel).map_err(WriteFailure::unknown)
            }
            Ok(false) => Err(self.unpublished(rel)),
            Err(failure) => Err(self.root_loss_first(failure)),
        }
    }

    /// [`settle_reported`](Self::settle_reported) for a staged commit that
    /// reports what it published: once it published, the root's check and
    /// the one look at the name ([`written_look`](Self::written_look)) come
    /// after the publication call, and so does a failed sync, so each of
    /// their failures is [`fs_ops::Committed::Unconfirmed`], the root's loss
    /// first; one that published nothing, and a failure at or before the
    /// publication call, answer as there.
    fn settle_committed(
        &self,
        rel: &str,
        committed: std::result::Result<fs_ops::StagedCommit, fs_ops::PublishFailure>,
    ) -> std::result::Result<fs_ops::Committed, fs_ops::WriteFailure> {
        use fs_ops::{Committed, PublishFailure, StagedCommit};
        let written = match committed {
            Ok(StagedCommit::Published { written, .. }) => written,
            Ok(StagedCommit::Unnamed) => return Err(self.unpublished(rel)),
            Err(PublishFailure::Call(failure)) => return Err(self.root_loss_first(failure)),
            Err(PublishFailure::AfterCall(error)) => {
                return Ok(Committed::Unconfirmed {
                    error: self.ensure_root_available().err().unwrap_or(error),
                })
            }
        };
        Ok(
            match self
                .ensure_root_available()
                .and_then(|()| self.written_look(rel, written))
            {
                Ok((stat, held)) => Committed::Written { stat, held },
                Err(error) => Committed::Unconfirmed { error },
            },
        )
    }

    /// The failure of a write of `rel` that published nothing: the root's
    /// loss where the root is lost, and otherwise the write conflict naming
    /// the time of the file at the path now, [`fs_ops::Published::No`].
    fn unpublished(&self, rel: &str) -> fs_ops::WriteFailure {
        fs_ops::WriteFailure::none(self.ensure_root_available().err().unwrap_or_else(|| {
            ChanError::WriteConflict {
                current_mtime_ns: self.stat(rel).ok().and_then(|stat| stat.mtime_ns),
            }
        }))
    }

    /// `failure` with the root's loss as its error where the root is lost,
    /// keeping whether the name may hold anything of the write.
    fn root_loss_first(&self, failure: fs_ops::WriteFailure) -> fs_ops::WriteFailure {
        fs_ops::WriteFailure {
            error: self.ensure_root_available().err().unwrap_or(failure.error),
            published: failure.published,
        }
    }

    /// The one look a reported staged commit takes at the name `rel` once it
    /// published there: the name is opened in its folder for reading,
    /// without following a link and without blocking, and the stat and the
    /// identity both come from that one handle, so no file put at the name
    /// between two looks lends its time. The handle is kept as the written
    /// file ([`WrittenFile`]) where it is the file `written` names, the
    /// temporary as its own handle read it after its last sync. Where the
    /// open is refused for the file's permissions alone (a replace keeps a
    /// mode this process cannot read), the look reads the name's metadata
    /// without following a link instead, and keeps nothing. Any other
    /// failure (a folder on the way, a name gone, a symlink at the name) is
    /// the error. An identity the handle cannot answer keeps nothing and
    /// fails nothing, since it is evidence alone.
    fn written_look(
        &self,
        rel: &str,
        written: Option<crate::file_identity::FileId>,
    ) -> Result<(FileStat, Option<WrittenFile>)> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
        let parent;
        let folder: &cap_std::fs::Dir =
            match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                Some(path) => {
                    parent = dir.open_dir(path)?;
                    &parent
                }
                None => &dir,
            };
        let looked = match open_to_look(folder, leaf) {
            Ok(file) => {
                #[cfg(any(test, feature = "test-hooks"))]
                written_look_hooks::run_after_open(&self.root_path.join(rel));
                let meta = file.metadata()?;
                let id = crate::file_identity::file_of_open(&file, &meta)
                    .ok()
                    .flatten();
                (
                    file_stat_from_cap(&meta),
                    WrittenFile::of_look(file, id, written),
                )
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                (file_stat_from_cap(&folder.symlink_metadata(leaf)?), None)
            }
            Err(error) => return Err(error.into()),
        };
        #[cfg(any(test, feature = "test-hooks"))]
        written_look_hooks::run(&self.root_path.join(rel));
        Ok(looked)
    }

    /// The checks a conditional text write makes of its text, for `text`
    /// published at `rel` over the file `judgment` judged: an editable-text
    /// name, and the text budget of a write over a file of the judged
    /// file's length. A refusal published nothing.
    fn judged_text_gates(
        &self,
        rel: &str,
        judgment: &FileJudgment,
        text: &str,
    ) -> std::result::Result<(), fs_ops::WriteFailure> {
        use fs_ops::WriteFailure;
        if !self.editable_text_gate(rel) {
            return Err(WriteFailure::none(ChanError::NotEditableText(
                rel.to_string(),
            )));
        }
        let limit = semantic_write_budget(Some(judgment.size()));
        let size = u64::try_from(text.len()).unwrap_or(u64::MAX);
        if size > limit {
            return Err(WriteFailure::none(ChanError::WriteTooLarge {
                kind: AtomicWriteKind::Text.label(),
                size,
                limit,
            }));
        }
        Ok(())
    }

    /// The end of a judged text publication: `text` replaces what `staged`
    /// holds and is published over the file `judgment` judged, in the
    /// folder the temporary was made in
    /// ([`fs_ops::StagedStream::commit_text_judged_in`]), with the folder
    /// synced after and `durability` saying what is synced above it, and
    /// settled as [`settle_reported`](Self::settle_reported) says.
    fn publish_text_judged(
        &self,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
        durability: fs_ops::Durability,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        let StagedWrite { rel, stream } = staged;
        let (dir, _) = self.resolve_io(&rel).map_err(fs_ops::WriteFailure::none)?;
        let published = stream.commit_text_judged_in(
            &dir,
            judgment,
            text.as_bytes(),
            durability,
            &self.publish_point(&rel),
        );
        self.settle_reported(&rel, published)
    }

    /// [`publish_text_judged`](Self::publish_text_judged), answering beside
    /// the stat the whole number of the file the path names after the
    /// publication, where that file is proved to be the one this call
    /// published. The temporary is pinned before its writable handle closes
    /// ([`fs_ops::StagedStream::commit_text_judged_numbered_in`]), and the
    /// pin is held through the rename, the folder's sync and the syncs
    /// above it, and until the path has been looked at once more from the
    /// root ([`pinned_at`](Self::pinned_at)). Where that look finds the
    /// pinned file at the path, the number and the stat answered are both
    /// read from the one handle the look opened, so a file's stat is never
    /// answered beside another file's number. `None` is a pin that could
    /// not be taken, and a path that by that look does not lead to the
    /// pinned file; the stat is then the one
    /// [`publish_text_judged`](Self::publish_text_judged) answers, of
    /// whatever the path holds. Neither fails the write, which publishes,
    /// syncs and settles exactly as that publication does. Its root check
    /// comes after the look: a root replaced meanwhile is the write's
    /// failure, with no number.
    ///
    /// Every number read of the write (the pin's, the last look's, and the
    /// two of a judged read's last comparison) is made under one key, this
    /// root and the file's path as a validated path is spelled, which is
    /// the key an observation of the file reads by: a test build answers
    /// all of them alike (`move_hooks`).
    fn publish_text_judged_numbered(
        &self,
        staged: StagedWrite,
        judgment: FileJudgment,
        text: &str,
        durability: fs_ops::Durability,
    ) -> std::result::Result<(FileStat, Option<FileNumber>), fs_ops::WriteFailure> {
        use fs_ops::StagedCommit;
        let StagedWrite { rel, stream } = staged;
        let (dir, rel_path) = self.resolve_io(&rel).map_err(fs_ops::WriteFailure::none)?;
        let rel = fs_ops::rel_path_text(&rel_path);
        #[cfg(any(test, feature = "test-hooks"))]
        let _scope = crate::move_hooks::scoped(self.root(), &rel);
        let committed = stream.commit_text_judged_numbered_in(
            &dir,
            judgment,
            text.as_bytes(),
            durability,
            &self.publish_point(&rel),
        );
        let (published, pin) = match committed {
            Ok(StagedCommit::Published { pin, .. }) => (Ok(true), pin),
            Ok(StagedCommit::Unnamed) => (Ok(false), None),
            Err(failure) => (Err(failure), None),
        };
        // The pin is dropped only once the path has been looked at: until
        // then no other file can answer the published file's number.
        let proved = pin.and_then(|pin| self.pinned_at(&dir, &rel, &pin));
        let stat = self.settle_reported(&rel, published)?;
        Ok(match proved {
            Some((stat, number)) => (stat, Some(number)),
            None => (stat, None),
        })
    }

    /// The last look of a numbered publication at the file it published:
    /// whether `rel`, a root-relative path as [`fs_ops::rel_path_text`]
    /// spells a validated one, leads from `root`, the root handle the write
    /// went through, to the file `pin` holds, and that file's stat and whole
    /// number where it does. The folders of `rel` are walked by their exact
    /// spelling with no link followed ([`pass_way`](Self::pass_way)), and
    /// the name is opened once, for its metadata alone
    /// ([`crate::file_identity::open_entry_at`]). The pin keeps its file's
    /// number from being given to another file, so a handle that answers
    /// the pin's number is of the published file itself, and the stat
    /// answered is read from that same handle. `None` is every other end: a
    /// folder on the way that is gone, or is a link or anything but a
    /// folder by now; a name that holds nothing, another kind of entry or
    /// another file, as where the file's folder was renamed aside inside
    /// the root and another put at its path; and a step that fails. Nothing
    /// is written or synced, and every handle the look opened is dropped
    /// before it answers.
    fn pinned_at(
        &self,
        root: &cap_std::fs::Dir,
        rel: &str,
        pin: &crate::file_identity::FilePin,
    ) -> Option<(FileStat, FileNumber)> {
        use crate::file_identity::{open_entry_at, EntryAt};
        move_point!(self.root(), rel, NumberedCompare).ok()?;
        let (dirs, leaf) = rel.rsplit_once('/').unwrap_or(("", rel));
        let way = self.pass_way(root, dirs).ok()?;
        if way.end != WayEnd::Whole {
            return None;
        }
        let folder = way.into_last(root).ok()?;
        let EntryAt::File(named) = open_entry_at(&folder, std::ffi::OsStr::new(leaf)).ok()? else {
            return None;
        };
        let number = self.number_at(rel, || FileNumber::of_handle(&named)).ok()?;
        if number != pin.number() {
            return None;
        }
        let meta = cap_std::fs::File::from_std(named).metadata().ok()?;
        Some((file_stat_from_cap(&meta), number))
    }

    /// Judge the regular file at `rel` for a replace that publishes later
    /// ([`FileJudgment`]): the leaf is opened once, through its opened
    /// parent, without following a symlink or blocking on a special file,
    /// and the handle is kept in the judgment. A symlink or another special
    /// file is `SpecialFile`, a directory is the error `not a file: <rel>`,
    /// and a missing file is `NotFound`.
    pub(crate) fn judge_file(&self, rel: &str) -> Result<FileJudgment> {
        let (rel_path, judged) = self.judge_name(rel)?;
        match judged {
            Judged::File(judgment) => Ok(judgment),
            Judged::Absent(error) => Err(map_cap_err(error, &rel_path)),
            Judged::Folder => Err(ChanError::Io(format!("not a file: {rel}"))),
            Judged::Special(kind) => Err(ChanError::SpecialFile {
                kind: kind.to_string(),
                path: rel_path,
            }),
        }
    }

    /// The look of [`judge_file`](Self::judge_file), answering what the name
    /// holds ([`Judged`]) beside the path it resolved: the root is checked,
    /// the folder is opened through the root handle and the leaf is judged
    /// in it without following a symlink or blocking on a special file.
    /// Every other failure is the error: the root's, a path the sandbox
    /// refuses, a folder on the way that is something else (the system's
    /// not-a-directory error for a file there), a look that fails.
    pub(crate) fn judge_name(&self, rel: &str) -> Result<(std::path::PathBuf, Judged)> {
        use crate::file_identity::Unjudged;

        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
        let parent = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => match dir.open_dir(parent) {
                Ok(parent) => Some(parent),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok((rel_path, Judged::Absent(error)));
                }
                Err(error) => return Err(map_cap_err(error, &rel_path)),
            },
            None => None,
        };
        let judged = match crate::file_identity::judge(parent.as_ref().unwrap_or(&*dir), leaf) {
            Ok(judgment) => Judged::File(judgment),
            Err(Unjudged::Directory) => Judged::Folder,
            Err(Unjudged::Special(kind)) => Judged::Special(kind),
            Err(Unjudged::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Judged::Absent(error)
            }
            Err(Unjudged::Io(error)) => return Err(map_cap_err(error, &rel_path)),
        };
        Ok((rel_path, judged))
    }

    /// Whether `rel` still names the file `judgment` judged, unwritten, and
    /// if so that file's stat and the SHA-256 of its bytes ([`JudgedLook`]).
    /// It writes nothing and judges nothing anew.
    ///
    /// The root is checked first, and the path is resolved as
    /// [`judge_file`](Self::judge_file) resolves it: the folder through the
    /// root handle, the leaf in it without following a link. The name, looked
    /// at without following a link, must hold the judged file, unwritten
    /// (the same file, length and modification time). The judgment's own
    /// handle may not read (on Linux, Android and Windows it is opened for
    /// its metadata alone), so the file is opened by its folder and leaf,
    /// without following a link and without blocking, and that handle must
    /// be the judged file. Through it come a stat, every byte up to the
    /// look's bound ([`crate::workspace::RECOVERY_RECORD_LIMIT`]), and a stat
    /// again that agrees in length and modification time; then a last look
    /// at the name must find the very identity the first found, its change
    /// time included, so a file written in place meanwhile, its time put
    /// back or not, is not read as live.
    ///
    /// Anything else at the name, at any of those looks (another file, the
    /// judged file with another length or modification time, no entry, a
    /// symlink, a directory, a special file, a folder on the way gone or no
    /// longer a folder), is [`JudgedLook::Moved`], and so is a file changed
    /// while it was read; a moved answer checks the root again, so a lost
    /// root is its error and never a moved file. An I/O failure that
    /// prevents an answer is the error: a folder on the way that cannot be
    /// opened, an open that fails while the name still holds the file, a
    /// look at the name, a stat or a read that fails, a file over the bound,
    /// or a read that gives fewer bytes than its stat announced. A write in
    /// place that keeps the length and lands within the same tick of the
    /// file system's clock as the file's last change moves neither time,
    /// and is not seen.
    pub(crate) fn judged_look(&self, rel: &str, judgment: &FileJudgment) -> Result<JudgedLook> {
        Ok(match self.judged_read(rel, judgment)? {
            JudgedRead::Moved => JudgedLook::Moved,
            JudgedRead::Live { stat, bytes } => {
                let sha256 = {
                    use sha2::{Digest, Sha256};
                    Sha256::digest(&bytes).into()
                };
                JudgedLook::Live { stat, sha256 }
            }
        })
    }

    /// The read of [`judged_look`](Self::judged_look), with its looks, its
    /// bound and its answers, keeping the bytes it read where it found the
    /// judged file live ([`JudgedRead`]).
    pub(crate) fn judged_read(&self, rel: &str, judgment: &FileJudgment) -> Result<JudgedRead> {
        use crate::file_identity::{file_at, node_of};
        use std::io::Read;

        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
        let folder = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => dir.open_dir(parent),
            None => dir.try_clone(),
        };
        let folder = match folder {
            Ok(folder) => folder,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return self.judged_moved();
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        };
        // The regular file the name holds now, `None` for no entry or
        // another kind of entry.
        let named = || match file_at(&folder, leaf) {
            Ok(id) => Ok(id),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(map_cap_err(error, &rel_path)),
        };
        let Some(before) = named()?.filter(|id| judgment.still_holds(id)) else {
            return self.judged_moved();
        };
        let mut file = match open_to_look(&folder, leaf) {
            Ok(file) => file,
            // An open refused because the name no longer holds the file (a
            // symlink or nothing there now) is the file's move; only one
            // the file itself refuses is a failure to answer.
            Err(error) => {
                return match named()? {
                    Some(now) if now == before => Err(map_cap_err(error, &rel_path)),
                    _ => self.judged_moved(),
                }
            }
        };
        if node_of(&file).map_err(|error| map_cap_err(error, &rel_path))? != before.node() {
            return self.judged_moved();
        }
        let first = self
            .look_stat(&file, rel, LookStat::First)
            .map_err(|error| map_cap_err(error, &rel_path))?;
        let stat = file_stat_from_cap(&first);
        let bound = crate::workspace::RECOVERY_RECORD_LIMIT;
        if stat.size > bound {
            return Err(ChanError::Io(format!(
                "{rel} holds {} bytes, over the {bound} a judged look reads",
                stat.size
            )));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(stat.size).unwrap_or(0));
        file.by_ref()
            .take(bound + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| map_cap_err(error, &rel_path))?;
        let second = self
            .look_stat(&file, rel, LookStat::Second)
            .map_err(|error| map_cap_err(error, &rel_path))?;
        let after = named()?;
        if second.len() != first.len()
            || mtime_ns_cap(&second) != mtime_ns_cap(&first)
            || after != Some(before)
        {
            return self.judged_moved();
        }
        if bytes.len() as u64 != stat.size {
            return Err(ChanError::Io(format!(
                "{rel} gave {} bytes where its stat announced {}",
                bytes.len(),
                stat.size
            )));
        }
        Ok(JudgedRead::Live { stat, bytes })
    }

    /// A judged read's answer for a name that no longer holds the judged
    /// file unwritten: moved while the root still answers, and the root's
    /// own error otherwise.
    fn judged_moved(&self) -> Result<JudgedRead> {
        self.ensure_root_available()?;
        Ok(JudgedRead::Moved)
    }

    /// Replace the file at `rel` from caller-fed chunks, judged: the file is
    /// judged first ([`judge_file`](Self::judge_file)), the body is staged as
    /// [`stage_atomic_stream`](Self::stage_atomic_stream) stages it, and the
    /// commit is [`commit_staged_judged`](Self::commit_staged_judged), so a
    /// file another writer put at the path or wrote while the body streamed
    /// is kept and the write is [`ChanError::WriteConflict`].
    pub(crate) fn write_atomic_stream_judged<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let judgment = self.judge_file(rel)?;
        let staged = self.stage_atomic_stream(rel, kind, feed)?;
        self.commit_staged_judged(staged, judgment)
    }

    /// Atomically replace one file from caller-fed chunks.
    pub(crate) fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.write_atomic_stream_as(rel, kind, fs_ops::Publication::Replace, feed)
    }

    /// [`write_atomic_stream`](Self::write_atomic_stream), publishing the
    /// file as `publication` says: a
    /// [`fs_ops::Publication::CreateOnly`] write is
    /// [`ChanError::WriteConflict`] where an entry has the file's name by
    /// its rename, which keeps that entry. Any write whose root or folder
    /// is not the one named once the body is synced publishes nothing: the
    /// root's loss where the root is lost
    /// ([`ensure_root_available`](Self::ensure_root_available)), and
    /// `WriteConflict` otherwise.
    pub(crate) fn write_atomic_stream_as<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        publication: fs_ops::Publication,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.write_atomic_stream_reported(rel, kind, publication, fs_ops::Durability::Folder, feed)
            .map_err(|failure| failure.error)
    }

    /// [`write_atomic_stream_as`](Self::write_atomic_stream_as), answering
    /// beside a failure whether the name may hold anything of the write:
    /// the gates, the preflight and everything up to the publication call
    /// are [`fs_ops::Published::No`]; the call answers for itself; the
    /// root's check and the final stat after it are
    /// [`fs_ops::Published::Unknown`]. `durability` says what is synced
    /// after the file's folder.
    pub(crate) fn write_atomic_stream_reported<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        publication: fs_ops::Publication,
        durability: fs_ops::Durability,
        feed: F,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.write_reported_in(None, rel, kind, publication, durability, feed)
    }

    /// [`write_atomic_stream_reported`](Self::write_atomic_stream_reported),
    /// replacing the file, into `folder`, the caller's handle of the folder
    /// `rel` names, which the caller opened and holds: the temporary is made
    /// in that very folder and takes the name there, never in a folder
    /// opened again by the path, and only while the path from the root
    /// still names `folder` once the body is synced. A path that names
    /// another folder by then, or none, publishes nothing and is
    /// [`ChanError::WriteConflict`], [`fs_ops::Published::No`]
    /// ([`fs_ops::stream_and_publish_into`]). The caller owns the no-follow
    /// walk, including the final check and any text sniff at the leaf.
    pub(crate) fn write_atomic_stream_into<F>(
        &self,
        folder: &cap_std::fs::Dir,
        still_named: impl Fn() -> bool,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.write_reported_in(
            Some((folder, &still_named)),
            rel,
            kind,
            fs_ops::Publication::Replace,
            fs_ops::Durability::Folder,
            feed,
        )
    }

    /// Check a sidecar target from the folder the store has already opened.
    /// The exclusive create of the actual temporary tests write permission.
    pub(crate) fn writable_in(
        &self,
        folder: &cap_std::fs::Dir,
        path: &std::path::Path,
    ) -> Result<WritableFile> {
        self.ensure_root_available()?;
        let leaf = path.file_name().ok_or(ChanError::PathEmpty)?;
        let stat = match folder.symlink_metadata(leaf) {
            Ok(metadata) => Some(writable_target_stat(&metadata, path)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(map_cap_err(error, path)),
        };
        if folder.dir_metadata()?.permissions().readonly() {
            return Err(ChanError::Io(format!(
                "destination directory is read-only: {}",
                path.parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .display()
            )));
        }
        Ok(WritableFile { stat })
    }

    /// The write of both: into `folder` where the caller holds one, else
    /// into the folder the path names when the write opens it.
    fn write_reported_in<F>(
        &self,
        folder: Option<(&cap_std::fs::Dir, &dyn Fn() -> bool)>,
        rel: &str,
        kind: AtomicWriteKind,
        publication: fs_ops::Publication,
        durability: fs_ops::Durability,
        feed: F,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        use fs_ops::WriteFailure;
        if folder.is_none() && kind == AtomicWriteKind::Text && !self.editable_text_gate(rel) {
            return Err(WriteFailure::none(ChanError::NotEditableText(
                rel.to_string(),
            )));
        }
        let path = self.rel(rel).map_err(WriteFailure::none)?;
        let writable = match folder {
            Some((folder, _)) => self.writable_in(folder, &path),
            None => self.ensure_writable(rel),
        }
        .map_err(WriteFailure::none)?;
        let destination = if writable.stat.is_some() {
            fs_ops::AtomicWriteDestination::Replace
        } else {
            fs_ops::AtomicWriteDestination::Create
        };
        let policy = self.write_policy(rel, kind, writable.stat.as_ref().map(|stat| stat.size));
        let root = self.dir();
        let (dir, target, point) = match folder {
            None => (&*root, path.as_path(), self.root_look()),
            Some((folder, still_named)) => {
                // A sidecar path can exceed the OS path limit. Only the
                // leaf goes to the writer, with the full walk at commit.
                let leaf = path
                    .file_name()
                    .ok_or_else(|| WriteFailure::none(ChanError::PathEmpty))?;
                let root = &root;
                let path = &path;
                let point = fs_ops::PublishPoint {
                    step: Box::new(|| {}),
                    root_named: Box::new(move |_| {
                        if !self.root_path_names(root)? || !still_named() {
                            return Ok(false);
                        }
                        self.writable_in(folder, path)?;
                        Ok(true)
                    }),
                };
                (folder, std::path::Path::new(leaf), point)
            }
        };
        let written = fs_ops::stream_and_publish_as(
            dir,
            target,
            destination,
            kind,
            policy.limit,
            policy.validate_utf8,
            publication,
            durability,
            &point,
            feed,
        );
        written.map_err(|failure| WriteFailure {
            error: self.write_failed(rel, &policy, failure.error),
            published: failure.published,
        })?;
        // The write may have begun while the root still existed and completed
        // through the retained capability after its pathname was removed.
        // Do not report that unreachable commit as success.
        self.ensure_root_available()
            .map_err(WriteFailure::unknown)?;
        match folder {
            None => self.stat(rel),
            Some(_) => dir
                .symlink_metadata(target)
                .map(|metadata| file_stat_from_cap(&metadata))
                .map_err(|error| map_cap_err(error, &path)),
        }
        .map_err(WriteFailure::unknown)
    }

    /// Create the file `rel` from caller-fed chunks, only where nothing has
    /// its name: [`ensure_creatable`](Self::ensure_creatable) refuses an
    /// entry there with `PathAlreadyExists(rel)` before the body streams,
    /// the budget is a new file's, and the body, complete and synced in a
    /// temporary beside the target, takes the name by a rename that refuses
    /// an existing destination ([`fs_ops::Publication::CreateNew`]). An
    /// entry that took the name meanwhile is kept and the write is
    /// `PathAlreadyExists`; a body whose folder is not the one the path
    /// names by then publishes nothing and is [`ChanError::WriteConflict`].
    /// The `judged_publish_hooks` hook of the target runs just before that
    /// last look at the folder and the rename.
    pub(crate) fn create_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.ensure_creatable(rel, kind)?;
        let policy = self.write_policy(rel, kind, None);
        let (dir, rel_path) = self.resolve_io(rel)?;
        fs_ops::create_stream_in(
            &dir,
            &rel_path,
            kind,
            policy.limit,
            policy.validate_utf8,
            &self.publish_point(rel),
            feed,
        )
        .map_err(|error| self.write_failed(rel, &policy, error))?;
        self.ensure_root_available()?;
        self.stat(rel)
    }

    /// The budget and UTF-8 rule of a write at `rel` over a file of
    /// `existing_size` bytes, `None` for a file that does not exist yet.
    fn write_policy(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        existing_size: Option<u64>,
    ) -> WritePolicy {
        let limit = match kind {
            AtomicWriteKind::Text => semantic_write_budget(existing_size),
            // The byte budget is this workspace's configured transfer ceiling,
            // not a compiled-in constant, so one server-reported value governs
            // uploads, copies and every other opaque-byte write. The
            // `max(existing_size, ...)` rule is unchanged: a file already
            // larger than the ceiling stays rewritable at its current size, so
            // lowering the ceiling cannot turn existing files read-only.
            AtomicWriteKind::Bytes => {
                std::cmp::max(existing_size.unwrap_or(0), self.transfer_max_bytes)
            }
        };
        let bytes_target_is_text = kind == AtomicWriteKind::Bytes && fs_ops::is_editable_text(rel);
        WritePolicy {
            limit,
            validate_utf8: kind == AtomicWriteKind::Text || bytes_target_is_text,
            bytes_target_is_text,
        }
    }

    /// The answer of a write at `rel` that failed with `error`. The root's
    /// loss comes first, over an incidental mid-delete I/O failure, so an
    /// editor autosave racing `rm -rf <root>` stays on the stable typed 404
    /// path; then bytes refused as invalid UTF-8 for an editable text file
    /// say so.
    fn write_failed(&self, rel: &str, policy: &WritePolicy, error: ChanError) -> ChanError {
        if let Err(lost) = self.ensure_root_available() {
            return lost;
        }
        if policy.bytes_target_is_text
            && matches!(
                &error,
                ChanError::Io(message) if message == "invalid UTF-8 in streamed text write"
            )
        {
            return non_utf8_editable_text(rel);
        }
        error
    }

    /// What a write of `rel` runs first at its publish point, an exclusive
    /// directory create just before its `mkdir`, and an empty text create
    /// just before it looks at its root and claims its name: the test hook
    /// set for the target's path in `judged_publish_hooks`, and nothing
    /// outside tests.
    fn publish_step<'a>(&'a self, rel: &'a str) -> impl Fn() + 'a {
        move || {
            #[cfg(any(test, feature = "test-hooks"))]
            judged_publish_hooks::run(&self.root_path.join(rel));
            #[cfg(not(any(test, feature = "test-hooks")))]
            let _ = (self, rel);
        }
    }

    /// What a write of `rel` meets at its publish point, after its body is
    /// synced and before its last look at the folder its path names:
    /// [`publish_step`](Self::publish_step), then the look of
    /// [`root_look`](Self::root_look).
    fn publish_point<'a>(&'a self, rel: &'a str) -> fs_ops::PublishPoint<'a> {
        fs_ops::PublishPoint {
            step: Box::new(self.publish_step(rel)),
            ..self.root_look()
        }
    }

    /// A publish point with no step and the look of
    /// [`root_path_names`](Self::root_path_names), for the one-phase replace,
    /// which runs no test hook.
    fn root_look(&self) -> fs_ops::PublishPoint<'_> {
        fs_ops::PublishPoint {
            step: Box::new(|| {}),
            root_named: Box::new(|dir: &cap_std::fs::Dir| self.root_path_names(dir)),
        }
    }

    /// Whether the root path names `dir` now
    /// ([`path_names_root`](Self::path_names_root)): the root handle a
    /// write resolved at its start, compared with that handle itself and not
    /// with the one this root holds now, which
    /// [`revalidate`](Self::revalidate) can replace while the write still
    /// goes through the old one.
    fn root_path_names(&self, dir: &cap_std::fs::Dir) -> Result<bool> {
        Self::path_names_root(&self.root_path, dir)
    }

    /// Whether `root_path` names the directory handle `root` now, by a look
    /// at the path that does not follow a final link. Unix looks at the path
    /// itself (`lstat`); Windows looks at the final name in the opened
    /// parent, and a path with no final name there (a drive root) cannot be
    /// renamed or replaced and names its directory. A look that fails is
    /// the root's error ([`root_error`]).
    fn path_names_root(root_path: &std::path::Path, root: &cap_std::fs::Dir) -> Result<bool> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            use std::os::unix::fs::MetadataExt as _;

            let looked = std::fs::symlink_metadata(root_path)
                .map_err(|error| root_error(root_path, &error))?;
            if !looked.file_type().is_dir() {
                return Ok(false);
            }
            let held = root
                .dir_metadata()
                .map_err(|error| root_error(root_path, &error))?;
            Ok((looked.dev(), looked.ino()) == (held.dev(), held.ino()))
        }
        #[cfg(windows)]
        {
            let (Some(parent), Some(leaf)) = (root_path.parent(), root_path.file_name()) else {
                return Ok(true);
            };
            let parent = if parent.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                parent
            };
            let parent = cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority())
                .map_err(|error| root_error(root_path, &error))?;
            let named = crate::file_identity::dir_at(&parent, leaf)
                .map_err(|error| root_error(root_path, &error))?;
            let held = crate::file_identity::dir_node(root)
                .map_err(|error| root_error(root_path, &error))?;
            Ok(named == Some(held))
        }
        #[cfg(not(any(unix, windows)))]
        {
            // No identity to compare, as `fs_ops::same_dir` has none here.
            let _ = (root_path, root);
            Ok(true)
        }
    }

    /// The look of [`path_names_root`](Self::path_names_root) for an opener
    /// that answers `std::io::Error`, such as the one a facade gives
    /// [`crate::drafts::PromotionTarget::resolve`]: `Ok` while `root_path`
    /// names `root`; [`crate::no_replace::moved`] naming `root_path` while
    /// it names another directory, anything else or nothing
    /// ([`ChanError::WorkspaceRootMissing`]), since another writer moved,
    /// replaced or removed the root and the directory the caller works in
    /// is not at its path; and a look that fails another way, the root
    /// error's message as `ErrorKind::Other`, since a root that cannot be
    /// looked at is not known to be moved.
    pub(crate) fn ensure_path_names_root(
        root_path: &std::path::Path,
        root: &cap_std::fs::Dir,
    ) -> std::io::Result<()> {
        match Self::path_names_root(root_path, root) {
            Ok(true) => Ok(()),
            Ok(false) | Err(ChanError::WorkspaceRootMissing(_)) => {
                Err(crate::no_replace::moved(root_path.to_path_buf()))
            }
            Err(error) => Err(std::io::Error::other(error.to_string())),
        }
    }

    /// Stream one regular file as bounded byte chunks.
    pub(crate) fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.read_bytes_bounded_slice(rel, 0, u64::MAX)
    }

    /// Stream a clamped byte window of one regular file.
    pub(crate) fn read_bytes_bounded_slice(
        &self,
        rel: &str,
        start: u64,
        len: u64,
    ) -> Result<BoundedFileReader> {
        use std::io::{Seek, SeekFrom};

        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut file = dir
            .open(&rel_path)
            .map_err(|error| map_cap_err(error, &rel_path))?;
        let stat = file_stat_from_cap(&file.metadata()?);
        let start = start.min(stat.size);
        let len = len.min(stat.size - start);
        let slice = (start, len);
        // Seek once, here, so a bad offset fails the caller before any
        // response framing is derived from the slice.
        file.seek(SeekFrom::Start(start)).map_err(ChanError::from)?;
        Ok(BoundedFileReader {
            stat,
            slice,
            file: Some(file),
            remaining: len,
        })
    }

    /// Read raw bytes from a regular file.
    pub(crate) fn read(&self, rel: &str) -> Result<Vec<u8>> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        use std::io::Read;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        Ok(buf)
    }

    /// Content-sniff whether `rel` is editable text.
    pub(crate) fn sniff_is_text(&self, rel: &str) -> bool {
        use std::io::Read;
        let Ok((dir, rel_path)) = self.resolve_io(rel) else {
            return false;
        };
        if ensure_regular_file_in(&dir, &rel_path).is_err() {
            return false;
        }
        let Ok(f) = dir.open(&rel_path) else {
            return false;
        };
        #[cfg(any(test, feature = "test-hooks"))]
        read_counts::add(&self.root_path.join(rel), read_counts::Count::SniffRead, 1);
        let mut buf = Vec::with_capacity(fs_ops::TEXT_SNIFF_BYTES);
        if f.take(fs_ops::TEXT_SNIFF_BYTES as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            return false;
        }
        fs_ops::looks_like_text(&buf)
    }

    /// The editable-text gate for `read_text` / `write_text` and
    /// friends: a path the extension classifier already types as text,
    /// OR any other path (every path `fs_ops::is_editable_text` refuses)
    /// whose leading bytes sniff as text.
    /// Keep the sniff out of `fs_ops::is_editable_text` (which stays a
    /// pure, I/O-free path predicate used in hot index walks); the
    /// content read belongs only on the per-file read/write path.
    fn editable_text_gate(&self, rel: &str) -> bool {
        fs_ops::is_editable_text(rel) || self.sniff_is_text(rel)
    }

    /// Read UTF-8 text behind the editable-text gate.
    pub(crate) fn read_text(&self, rel: &str) -> Result<String> {
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        use std::io::Read;
        let mut buf = String::new();
        f.read_to_string(&mut buf)?;
        Ok(buf)
    }

    /// Read UTF-8 text plus the open-handle stat.
    pub(crate) fn read_text_with_stat(&self, rel: &str) -> Result<(String, FileStat)> {
        use std::io::Read;
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        let meta = f.metadata()?;
        #[cfg(any(test, feature = "test-hooks"))]
        read_counts::add(&self.root_path.join(rel), read_counts::Count::WholeRead, 1);
        let mut content = String::new();
        f.read_to_string(&mut content)?;
        let stat = FileStat {
            size: meta.len(),
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: false,
        };
        Ok((content, stat))
    }

    /// Read at most `max_bytes` of UTF-8 text from the start of a file,
    /// behind the editable-text gate, plus the open-handle stat.
    pub(crate) fn read_text_with_stat_bounded(
        &self,
        rel: &str,
        max_bytes: usize,
    ) -> Result<(String, FileStat)> {
        self.read_text_with_stat_bounded_from(rel, max_bytes, 0)
    }

    /// Read one bounded UTF-8 page from a byte offset, including the open
    /// handle's stat. Up to three preceding bytes fit within the read cap so
    /// an offset inside a character can name that character's first byte.
    pub(crate) fn read_text_with_stat_bounded_from(
        &self,
        rel: &str,
        max_bytes: usize,
        offset: u64,
    ) -> Result<(String, FileStat)> {
        use std::io::{Read, Seek, SeekFrom};
        bounded_page_fits(max_bytes, offset)?;
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        let meta = f.metadata()?;
        let stat = FileStat {
            size: meta.len(),
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: false,
        };
        let text = bounded_page(stat.size, max_bytes, offset, |start, limit| {
            f.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::with_capacity(limit as usize);
            f.take(limit).read_to_end(&mut bytes)?;
            Ok(bytes)
        })?;
        Ok((text, stat))
    }

    /// Stream UTF-8 text chunks after the open-handle stat, to the end of the
    /// file. `Done` follows only a read of the file the stat announced: the
    /// read fails instead, after whatever chunks it streamed, when it got
    /// fewer bytes than that stat's size, or when the handle's size or
    /// modification time at the end differs from the stat's, or its change
    /// time does while the file still has a name, so no reader takes for the
    /// file a part of it, or a text spliced from two versions of it (a file
    /// truncated, appended to or written again in place while it was read,
    /// its modification time put back or not). The change time is the
    /// inode's `ctime` on Unix and the handle's `ChangeTime` on Windows,
    /// whose query failing fails the read as a stat of the handle that fails
    /// does; where the platform reports none, the size and the modification
    /// time decide alone, and a rewrite in place that keeps the size and puts
    /// the modification time back is not seen there. On any platform, a write
    /// in place that keeps the size and lands within the same tick of the
    /// file system's clock as the file's last change moves neither time, so a
    /// read it falls inside ends in `Done`. A file
    /// with no link left at the end (replaced by a rename or removed while
    /// it was read, which moves its change time as its last link goes) reads
    /// whole: the handle read one version of it to the end. What that leaves
    /// unseen is a file both rewritten in place, its size and modification
    /// time put back, and replaced or removed during the same read. A file
    /// being written fails each read until it is quiet. A kernel pseudo-file
    /// whose stat does not move (procfs reports a size of 0 and holds text)
    /// says `Done` over everything it read; one that reports more than it
    /// holds (sysfs reports 4096) reads short and fails, as does a file on a
    /// mount whose cached size overstates it.
    pub(crate) fn read_text_with_stat_chunked<F>(
        &self,
        rel: &str,
        chunk_size: usize,
        mut on_event: F,
    ) -> Result<()>
    where
        F: FnMut(TextReadEvent<'_>) -> bool,
    {
        use std::io::Read;
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        let (dir, rel_path) = self.resolve_io(rel)?;
        ensure_regular_file_in(&dir, &rel_path)?;
        let mut f = dir.open(&rel_path).map_err(ChanError::from)?;
        let meta = f.metadata()?;
        let stat = FileStat {
            size: meta.len(),
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: false,
        };
        let changed = self.chunked_read_change_time(&f, &meta, rel, LookStat::First)?;
        if !on_event(TextReadEvent::Meta(&stat)) {
            return Ok(());
        }

        let mut read_buf = vec![0u8; chunk_size.max(1)];
        let mut pending = Vec::new();
        let mut streamed = 0u64;
        loop {
            let n = f.read(&mut read_buf)?;
            if n == 0 {
                break;
            }
            streamed += n as u64;
            pending.extend_from_slice(&read_buf[..n]);
            if !emit_valid_utf8_chunks(rel, &mut pending, &mut on_event)? {
                return Ok(());
            }
        }
        if streamed < stat.size {
            return Err(ChanError::Io(format!(
                "{rel} was cut short while it was read: it held {} bytes when the read began and \
                 {streamed} were read; read it again",
                stat.size
            )));
        }
        let end = f.metadata()?;
        let changed_since =
            self.chunked_read_change_time(&f, &end, rel, LookStat::Second)? != changed;
        if end.len() != stat.size
            || mtime_ns_cap(&end) != stat.mtime_ns
            || (changed_since && still_linked(&f, &end))
        {
            return Err(ChanError::Io(format!(
                "{rel} was written while it was read: it held {} bytes when the read began and \
                 {} at its end; read it again once it is quiet",
                stat.size,
                end.len()
            )));
        }
        if !pending.is_empty() {
            return Err(ChanError::Io(format!(
                "invalid UTF-8 in editable text file: {rel}"
            )));
        }
        let _ = on_event(TextReadEvent::Done);
        Ok(())
    }

    /// Decide whether to buffer from the handle's stat alone. A caller can
    /// release its path lock before even the sniff of a larger file.
    pub(crate) fn read_cold_text(&self, rel: &str) -> Result<ColdTextRead> {
        self.ensure_root_available()?;
        let (dir, path) = self.resolve_io(rel)?;
        let leaf = path.file_name().ok_or(ChanError::PathEmpty)?;
        let folder = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => Arc::new(dir.open_dir(parent).map_err(|e| map_cap_err(e, &path))?),
            None => dir,
        };
        let named = folder
            .symlink_metadata(leaf)
            .map_err(|e| map_cap_err(e, &path))?;
        regular_file(&named, &path)?;
        let file = open_to_look(&folder, leaf).map_err(|e| map_cap_err(e, &path))?;
        let meta = file.metadata()?;
        regular_file(&meta, &path)?;
        let changed = self.chunked_read_change_time(&file, &meta, rel, LookStat::First)?;
        let mut reader = LargeTextReader {
            file,
            stat: file_stat_from_cap(&meta),
            changed,
            rel: rel.to_owned(),
            pending: Vec::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            hook_path: self.root_path.join(rel),
        };
        if reader.stat.size > crate::TEXT_WRITE_LIMIT {
            return Ok(ColdTextRead::Large(reader));
        }
        reader.text_stat()?;
        reader.fill(reader.stat.size as usize)?;
        reader.finish()?;
        let content = String::from_utf8(reader.pending)
            .map_err(|_| ChanError::Io(format!("invalid UTF-8 in editable text file: {rel}")))?;
        Ok(ColdTextRead::Buffered {
            content,
            stat: reader.stat,
        })
    }
}

/// A disk text read split at [`crate::TEXT_WRITE_LIMIT`] to bound the
/// amount a caller must read while serializing access to the path.
#[derive(Debug)]
pub enum ColdTextRead {
    /// The whole, verified UTF-8 file, preserving line endings.
    Buffered { content: String, stat: FileStat },
    /// The same handle that supplied the size, still at byte zero.
    Large(LargeTextReader),
}

/// A large file opened by [`crate::Workspace::read_cold_text`]. Its
/// editable-text gate runs on this handle when the caller resumes.
#[derive(Debug)]
pub struct LargeTextReader {
    file: cap_std::fs::File,
    stat: FileStat,
    changed: Option<(i64, i64)>,
    rel: String,
    pending: Vec<u8>,
    #[cfg(any(test, feature = "test-hooks"))]
    hook_path: std::path::PathBuf,
}

impl LargeTextReader {
    /// Check the text gate before reporting an oversized file. Keep any
    /// bytes needed for the sniff so [`Self::stream`] can deliver them.
    pub fn text_stat(&mut self) -> Result<&FileStat> {
        if !fs_ops::is_editable_text(&self.rel) {
            let len = self.stat.size.min(fs_ops::TEXT_SNIFF_BYTES as u64) as usize;
            if self.pending.len() < len {
                self.fill(len)?;
            }
            if !fs_ops::looks_like_text(&self.pending[..len]) {
                return Err(ChanError::NotEditableText(self.rel.clone()));
            }
        }
        Ok(&self.stat)
    }

    /// One bounded UTF-8 page from the byte `offset`, cut from this
    /// reader's handle, the file [`crate::Workspace::read_cold_text`]
    /// admitted, and never by opening the name again: what holds the name
    /// now does not change the page. The rules, the errors and the stat
    /// answered are those of
    /// [`crate::Workspace::read_text_with_stat_bounded_from`] over that
    /// file, its stat being this reader's. The editable-text gate runs
    /// first, as [`text_stat`](Self::text_stat) runs it, and the page is read
    /// by reads that name their offset, so the bytes the gate's sniff took do
    /// not move it. The page ends the reader.
    pub fn read_bounded_from(
        mut self,
        max_bytes: usize,
        offset: u64,
    ) -> Result<(String, FileStat)> {
        bounded_page_fits(max_bytes, offset)?;
        self.text_stat()?;
        let text = bounded_page(self.stat.size, max_bytes, offset, |start, limit| {
            read_window_at(&self.file, start, limit)
        })?;
        Ok((text, self.stat))
    }

    /// Emit the opened file's metadata, UTF-8 chunks and, only after the
    /// exact byte count and final stat agree, `Done`. Returning false stops
    /// the read without error or further events.
    pub fn stream(mut self, mut on_event: impl FnMut(TextReadEvent<'_>) -> bool) -> Result<()> {
        const _: () = assert!(crate::TEXT_READ_CHUNK_SIZE > fs_ops::TEXT_SNIFF_BYTES);
        if !on_event(TextReadEvent::Meta(self.text_stat()?)) {
            return Ok(());
        }
        let mut remaining = self.stat.size - self.pending.len() as u64;
        while remaining > 0 {
            let len = remaining.min((crate::TEXT_READ_CHUNK_SIZE - self.pending.len()) as u64);
            self.fill(self.pending.len() + len as usize)?;
            remaining -= len;
            if !emit_valid_utf8_chunks(&self.rel, &mut self.pending, &mut on_event)? {
                return Ok(());
            }
        }
        self.finish()?;
        if !self.pending.is_empty() {
            return Err(ChanError::Io(format!(
                "invalid UTF-8 in editable text file: {}",
                self.rel
            )));
        }
        let _ = on_event(TextReadEvent::Done);
        Ok(())
    }

    /// Retain any sniffed prefix or unfinished UTF-8 character.
    fn fill(&mut self, len: usize) -> Result<()> {
        use std::io::Read;
        let additional = len - self.pending.len();
        self.pending.reserve_exact(additional);
        self.file
            .by_ref()
            .take(additional as u64)
            .read_to_end(&mut self.pending)?;
        if self.pending.len() != len {
            return Err(ChanError::Io(format!(
                "{} was cut short while it was read",
                self.rel
            )));
        }
        Ok(())
    }

    /// Check EOF explicitly even for a zero-size stat. A file replaced
    /// while open can lose its last link and change time without a write.
    fn finish(&mut self) -> Result<()> {
        use std::io::Read;
        loop {
            match self.file.read(&mut [0]) {
                Ok(0) => break,
                Ok(_) => {
                    return Err(ChanError::Io(format!(
                        "{} exceeded its stated size",
                        self.rel
                    )))
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        let end = self.file.metadata()?;
        #[cfg(any(test, feature = "test-hooks"))]
        look_hooks::run_chunked_read_change_time(&self.hook_path, LookStat::Second)?;
        let changed = change_time_queried(&self.file, &end)? != self.changed;
        if end.len() != self.stat.size
            || mtime_ns_cap(&end) != self.stat.mtime_ns
            || (changed && still_linked(&self.file, &end))
        {
            return Err(ChanError::Io(format!(
                "{} was written while it was read",
                self.rel
            )));
        }
        Ok(())
    }
}

impl RootedFs {
    /// Look at the file `rel` names ([`Look`]): absent, no look, cannot be
    /// read, or present and read whole through one handle between two
    /// stats that agree. It never follows a final symlink and never blocks
    /// on a FIFO: the name is classified by a look in its opened folder that
    /// follows no link, before anything is opened, and then opened without
    /// following a link and without blocking. The root is checked first, so
    /// a lost root is never read as an absent file.
    pub(crate) fn look(&self, rel: &str) -> Look {
        // The root's check comes first: a remount it adopts replaces the
        // handle the look then reads through.
        if let Err(error) = self.ensure_root_available() {
            return root_unanswered(error);
        }
        let (dir, rel_path) = match self.resolve_io(rel) {
            Ok(resolved) => resolved,
            Err(error) => return Look::CannotBeRead { error, stat: None },
        };
        if rel_path.file_name().is_none() {
            return Look::CannotBeRead {
                error: ChanError::PathEmpty,
                stat: None,
            };
        }
        let folder = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => dir.open_dir(parent),
            None => dir.try_clone(),
        };
        let folder = match folder {
            Ok(folder) => folder,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.absent(map_cap_err(error, &rel_path));
            }
            Err(error) => {
                return Look::CannotBeRead {
                    error: map_cap_err(error, &rel_path),
                    stat: None,
                }
            }
        };
        #[cfg(unix)]
        let way = way_to(&dir, &rel_path, &folder);
        let at = LookAt {
            #[cfg(unix)]
            root: dir,
            #[cfg(unix)]
            way,
        };
        self.look_in(rel, &rel_path, folder, at)
    }

    /// The look at the file `rel_path` names, from its opened folder on:
    /// `folder` is the directory the file's name is looked at in, however
    /// the caller reached it, and `at` what the caller found on the way
    /// there. The name is looked at with no link followed, opened without
    /// following a link and without blocking, and read whole through that
    /// one handle between two stats that agree, within the look's bound
    /// and through its text gate, with every answer of [`look`](Self::look).
    fn look_in(
        &self,
        rel: &str,
        rel_path: &std::path::Path,
        folder: cap_std::fs::Dir,
        at: LookAt,
    ) -> Look {
        use std::io::Read;

        #[cfg(not(unix))]
        let LookAt {} = at;
        let Some(leaf) = rel_path.file_name() else {
            return Look::CannotBeRead {
                error: ChanError::PathEmpty,
                stat: None,
            };
        };
        let named = match folder.symlink_metadata(leaf) {
            Ok(named) => named,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.absent(map_cap_err(error, rel_path));
            }
            Err(error) => return stat_failed(error, rel_path, None),
        };
        if let Err(error) = look_regular_file(&named, rel, rel_path) {
            return Look::CannotBeRead {
                error,
                stat: Some(file_stat_from_cap(&named)),
            };
        }
        let opened =
            move_point!(self.root(), rel, ObserveOpen).and_then(|()| open_to_look(&folder, leaf));
        let mut file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.absent(map_cap_err(error, rel_path));
            }
            Err(error) => {
                return Look::CannotBeRead {
                    error: map_cap_err(error, rel_path),
                    stat: Some(file_stat_from_cap(&named)),
                }
            }
        };
        let first = match self.look_stat(&file, rel, LookStat::First) {
            Ok(first) => first,
            Err(error) => return stat_failed(error, rel_path, Some(file_stat_from_cap(&named))),
        };
        // Taken now, before the first byte is read, as the chunked read takes
        // it: on Windows the change time is the live handle's, not the
        // stat's, so asked after the read it would already show a change
        // made during the read.
        let changed = match self.look_change_time(&file, &first, rel, LookStat::First) {
            Ok(changed) => changed,
            Err(error) => return stat_failed(error, rel_path, Some(file_stat_from_cap(&first))),
        };
        let stat = file_stat_from_cap(&first);
        if let Err(error) = look_regular_file(&first, rel, rel_path) {
            return Look::CannotBeRead {
                error,
                stat: Some(stat),
            };
        }
        // Taken at the first stat, before the first byte is read, as a side's
        // look takes it.
        let id = match crate::file_identity::file_of_open(&file, &first) {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Look::CannotBeRead {
                    error: ChanError::Io(format!("{rel} is not a regular file")),
                    stat: Some(stat),
                }
            }
            Err(error) => {
                return Look::CannotBeRead {
                    error: map_cap_err(error, rel_path),
                    stat: Some(stat),
                }
            }
        };
        // Every text a document session can hold is within the record
        // limit, whatever the transfer ceiling is.
        let bound = crate::workspace::RECOVERY_RECORD_LIMIT;
        if stat.size > bound {
            return Look::CannotBeRead {
                error: ChanError::Io(past_the_look_bound(rel, stat.size)),
                stat: Some(stat),
            };
        }
        let mut bytes = Vec::with_capacity(usize::try_from(stat.size).unwrap_or(0));
        let read = move_point!(self.root(), rel, ObserveRead)
            .and_then(|()| file.by_ref().take(bound + 1).read_to_end(&mut bytes));
        if let Err(error) = read {
            return Look::CannotBeRead {
                error: map_cap_err(error, rel_path),
                stat: Some(stat),
            };
        }
        let second = match self.look_stat(&file, rel, LookStat::Second) {
            Ok(second) => second,
            Err(error) => return stat_failed(error, rel_path, Some(stat)),
        };
        let changed_since = match self.look_change_time(&file, &second, rel, LookStat::Second) {
            Ok(now) => now != changed,
            Err(error) => return stat_failed(error, rel_path, Some(stat)),
        };
        if second.len() != first.len()
            || mtime_ns_cap(&second) != mtime_ns_cap(&first)
            || changed_since
        {
            return Look::NoLook(ChanError::Io(format!(
                "{rel} changed while it was looked at: it held {} bytes at the first stat and {} \
                 at the second; look again once it is quiet",
                first.len(),
                second.len()
            )));
        }
        if bytes.len() as u64 != stat.size {
            return Look::CannotBeRead {
                error: ChanError::Io(format!(
                    "{rel} gave {} bytes where its stat announced {}",
                    bytes.len(),
                    stat.size
                )),
                stat: Some(stat),
            };
        }
        let sniffed = &bytes[..bytes.len().min(fs_ops::TEXT_SNIFF_BYTES)];
        if !fs_ops::is_editable_text(rel) && !fs_ops::looks_like_text(sniffed) {
            return Look::CannotBeRead {
                error: ChanError::NotEditableText(rel.to_string()),
                stat: Some(stat),
            };
        }
        let sha256 = {
            use sha2::{Digest, Sha256};
            Sha256::digest(&bytes).into()
        };
        Look::Present(LookedFile {
            rel: rel.to_string(),
            bytes,
            sha256,
            stat,
            file,
            folder,
            leaf: leaf.to_os_string(),
            id,
            #[cfg(unix)]
            root: at.root,
            #[cfg(unix)]
            root_path: self.root_path.clone(),
            #[cfg(unix)]
            way: at.way,
            top: self.climb_top(),
        })
    }

    /// A look's answer for a name found absent: absent while the root still
    /// answers, and the root's own answer otherwise.
    fn absent(&self, error: ChanError) -> Look {
        match self.ensure_root_available() {
            Ok(()) => Look::Absent(error),
            Err(lost) => root_unanswered(lost),
        }
    }

    /// Observe the regular file `rel` names ([`Observation`]): read it
    /// whole, and prove that `rel`, by its exact spelling and with no link
    /// followed, named that one file in this root's own volume from before
    /// the read until after it. `rel` is a root-relative path as
    /// [`fs_ops::rel_path_text`] spells a validated one. In this sequence:
    ///
    /// 1. The root's check ([`root_stands`](Self::root_stands)).
    /// 2. The root handle is taken, and its volume read.
    /// 3. A walk from that handle through each folder of `rel`
    ///    ([`pass_way`](Self::pass_way)). Each folder passed is proved
    ///    three ways: its folder lists its name byte for byte; its name and
    ///    the handle it was passed through answer one whole number
    ///    ([`passed_number`](Self::passed_number)), which is kept; and it
    ///    lies in the root's volume ([`same_domain`]).
    /// 4. The file: its folder lists its name byte for byte; its name,
    ///    looked at with no link followed, holds a regular file; it is read
    ///    as [`look`](Self::look) reads a file, from that folder's handle;
    ///    the handle it was read through answers the number its name
    ///    answered; and it lies in the root's volume itself, since a file
    ///    can be a mount point of its own.
    /// 5. A second walk from the same root handle: every folder listed,
    ///    numbered and placed in the root's volume again, each number the
    ///    one kept; the file's name listed again, then opened once with no
    ///    link followed, that one handle answering the number kept and
    ///    lying in the root's volume; and the root handle's volume read
    ///    again, the one step 2 read.
    /// 6. The root's check again, and the root handle still the one taken.
    ///
    /// The second walk reads each volume from a handle it opened itself,
    /// through the name as it stands by then. A mount put over a folder or
    /// over the file since the first walk leaves the entry its number and
    /// changes the mount its name leads through, and only such a handle
    /// shows that. The root is another matter: both walks start at the
    /// root handle, and a walk that starts at a handle never crosses a
    /// mount put over that handle's own path, so no folder and no file is
    /// reached through a mount put over the root's own path. What the
    /// second read of the root handle's volume can find is that volume
    /// answering differently, or not at all. Whether the root's path still
    /// holds the directory the handle is, by its number, is the last
    /// check's rule ([`root_moved`](Self::root_moved)).
    ///
    /// A name listed only in another spelling, a name that holds the wrong
    /// kind of entry, a folder or the file outside the root's volume, and a
    /// file a look cannot read as text are answered as soon as they are
    /// found. A name is not there only where its folder does not list it
    /// and a look at it, made after that listing, finds nothing; that is
    /// answered only after the root's check passed again. Anything that
    /// fails, and two looks at one name that disagree before the file is
    /// read, are a fault; a difference the second walk or the last check
    /// finds is a change. No error is ever answered as absence, and none as
    /// a file.
    ///
    /// Every directory handle the walks opened is dropped before the answer:
    /// a file read keeps the one handle it was read through.
    pub(crate) fn observe_named(&self, rel: &str) -> Observation {
        let failed = |cause: Unobserved, doing: &str, error: std::io::Error| {
            let context = format!("observing {rel}: {doing}");
            Observation::Unobserved(cause, ChanError::io_with_context(error, context))
        };
        let differs = |cause: Unobserved, how: &str| {
            Observation::Unobserved(cause, ChanError::Io(format!("observing {rel}: {how}")))
        };

        if let Err(error) = self.root_stands() {
            return Observation::Unobserved(Unobserved::Fault, error);
        }
        let (root, root_number) = self.root_held();
        let Some(root_number) = root_number else {
            let how = "the workspace root answered no file number when it was opened";
            return differs(Unobserved::Fault, how);
        };
        let root_domain = match self.domain_at("", &*root) {
            Ok(domain) => domain,
            Err(error) => {
                let doing = "reading the volume that holds the workspace root";
                return failed(Unobserved::Fault, doing, error);
            }
        };
        let (dirs, leaf) = rel.rsplit_once('/').unwrap_or(("", rel));
        let leaf_name = std::ffi::OsStr::new(leaf);

        let walked = self.walk_proved(&root, dirs, leaf, rel, &root_domain);
        let (way, numbers) = match walked {
            Ok(walked) => walked,
            Err(WalkEnd::Unproved(Unproved::Absent)) => {
                return self
                    .root_moved(rel, &root)
                    .unwrap_or(Observation::Unproved(Unproved::Absent));
            }
            Err(WalkEnd::Unproved(why)) => return Observation::Unproved(why),
            Err(WalkEnd::Differs(how)) => return differs(Unobserved::Fault, how),
            Err(WalkEnd::Failed(doing, error)) => return failed(Unobserved::Fault, doing, error),
        };
        let folder = match way.into_last(&root) {
            Ok(folder) => folder,
            Err(error) => return failed(Unobserved::Fault, "keeping its folder's handle", error),
        };

        let named = match self.number_at(rel, || FileNumber::at(&folder, leaf_name)) {
            Ok(Some((named, EntryKind3::File))) => named,
            Ok(Some(_)) => return Observation::Unproved(Unproved::Kind),
            Ok(None) => {
                let how = "its name was listed and then held nothing";
                return differs(Unobserved::Fault, how);
            }
            Err(error) => return failed(Unobserved::Fault, "looking at its name", error),
        };
        let at = LookAt {
            #[cfg(unix)]
            root: Arc::clone(&root),
            #[cfg(unix)]
            way: None,
        };
        let looked = match self.look_in(rel, std::path::Path::new(rel), folder, at) {
            Look::Present(looked) => looked,
            Look::CannotBeRead { error, stat } => {
                // The look's bound and its text gate say what the file is;
                // every other refusal is a step that failed.
                let gated = match (&error, &stat) {
                    (ChanError::NotEditableText(_), _) => true,
                    (ChanError::Io(said), Some(stat)) => {
                        *said == past_the_look_bound(rel, stat.size)
                    }
                    _ => false,
                };
                if gated {
                    return Observation::Unproved(Unproved::CannotBeRead);
                }
                return Observation::Unobserved(Unobserved::Fault, error);
            }
            Look::Absent(error) | Look::NoLook(error) => {
                return Observation::Unobserved(Unobserved::Fault, error);
            }
        };
        match self.number_at(rel, || looked.file_number()) {
            Ok(held) if held == named => {}
            Ok(_) => {
                let how = "its name and the handle it was read through are two files";
                return differs(Unobserved::Fault, how);
            }
            Err(error) => {
                let doing = "reading the number of the handle it was read through";
                return failed(Unobserved::Fault, doing, error);
            }
        }
        match self.domain_at(rel, &looked.file) {
            Ok(domain) if same_domain(&root_domain, &domain) => {}
            Ok(_) => return Observation::Unproved(Unproved::Domain),
            Err(error) => {
                return failed(Unobserved::Fault, "reading the volume that holds it", error);
            }
        }
        let read = looked.into_read(
            named,
            ObservedRoot {
                number: root_number,
                domain: root_domain,
            },
        );

        if let Err(error) = move_point!(self.root(), rel, ObserveRewalk) {
            return failed(Unobserved::Fault, "walking to it again", error);
        }
        match self.walk_proved(&root, dirs, leaf, rel, &read.root.domain) {
            Ok((way, again)) => {
                if again != numbers {
                    let how = "a folder on the way to it is another directory";
                    return differs(Unobserved::Changed, how);
                }
                let folder = match way.into_last(&root) {
                    Ok(folder) => folder,
                    Err(error) => {
                        let doing = "keeping its folder's handle again";
                        return failed(Unobserved::Fault, doing, error);
                    }
                };
                // The name is opened, not only looked at: a mount put over
                // the file since it was read leaves the name its number,
                // and only a handle opened through the name tells where the
                // name leads by now.
                let closing = self.number_at(rel, || {
                    use crate::file_identity::{open_entry_at, EntryAt};
                    Ok(match open_entry_at(&folder, leaf_name)? {
                        EntryAt::File(opened) => Some((FileNumber::of_handle(&opened)?, opened)),
                        _ => None,
                    })
                });
                let opened = match closing {
                    Ok(Some((again, opened))) if again == read.number => opened,
                    Ok(_) => return differs(Unobserved::Changed, "its name holds another entry"),
                    Err(error) => {
                        return failed(Unobserved::Fault, "looking at its name again", error);
                    }
                };
                match self.domain_at(rel, &opened) {
                    Ok(domain) if same_domain(&read.root.domain, &domain) => {}
                    Ok(_) => {
                        let how = "its name leads to another volume than it was read in";
                        return differs(Unobserved::Changed, how);
                    }
                    Err(error) => {
                        let doing = "reading the volume its name leads to";
                        return failed(Unobserved::Fault, doing, error);
                    }
                }
            }
            Err(WalkEnd::Failed(doing, error)) => return failed(Unobserved::Fault, doing, error),
            Err(WalkEnd::Unproved(_) | WalkEnd::Differs(_)) => {
                let how = "the way to it is not what it was when it was read";
                return differs(Unobserved::Changed, how);
            }
        }
        match self.domain_at("", &*root) {
            Ok(domain) if same_domain(&read.root.domain, &domain) => {}
            Ok(_) => {
                let how = "the workspace root answers another volume than it did before the read";
                return differs(Unobserved::Changed, how);
            }
            Err(error) => {
                let doing = "reading the volume that holds the workspace root again";
                return failed(Unobserved::Fault, doing, error);
            }
        }

        if let Some(moved) = self.root_moved(rel, &root) {
            return moved;
        }
        Observation::Read(Box::new(read))
    }

    /// The check that closes an observation of `rel` made through the root
    /// handle `root`: the root's check ([`root_stands`](Self::root_stands)),
    /// and this value's root handle still that same one. `None` where both
    /// hold; otherwise what the observation answers in place of what it
    /// found: a change where another directory, or nothing, is at the
    /// root's path or the root was opened again, and a fault where the check
    /// itself failed.
    fn root_moved(&self, rel: &str, root: &Arc<cap_std::fs::Dir>) -> Option<Observation> {
        self.root_changed(rel, root)
            .map(|(cause, error)| Observation::Unobserved(cause, error))
    }

    /// What [`root_moved`](Self::root_moved) found, as the cause and the
    /// error an observation of either kind answers it with.
    fn root_changed(
        &self,
        rel: &str,
        root: &Arc<cap_std::fs::Dir>,
    ) -> Option<(Unobserved, ChanError)> {
        if let Err(error) = self.root_stands() {
            let cause = match error {
                ChanError::RootUnavailable { .. } | ChanError::Io(_) => Unobserved::Fault,
                _ => Unobserved::Changed,
            };
            return Some((cause, error));
        }
        if !Arc::ptr_eq(root, &self.dir()) {
            return Some((
                Unobserved::Changed,
                ChanError::Io(format!(
                    "observing {rel}: the workspace root was opened again meanwhile"
                )),
            ));
        }
        None
    }

    /// Observe the entry at `rel`, a root-relative path as
    /// [`fs_ops::rel_path_text`] spells a validated one, without reading
    /// it: [`observe_named`](Self::observe_named) for a name whose bytes
    /// are not the question, a regular file's or, with `folder`, a
    /// folder's. It changes nothing and syncs nothing, and makes that
    /// observation's steps in their sequence with the read left out:
    ///
    /// 1. The root's check ([`root_stands`](Self::root_stands)).
    /// 2. The root handle, and the read of its volume.
    /// 3. A first walk from that handle that follows no link, every folder
    ///    on the way listed by its exact spelling, numbered and placed in
    ///    the root's volume, and then the name listed by its exact
    ///    spelling ([`walk_proved`](Self::walk_proved)).
    /// 4. The name, looked at with no link followed, holds an entry of the
    ///    kind asked; it is opened once for its metadata alone, and that
    ///    one handle answers the number the look answered and lies in the
    ///    root's volume, since an entry can be a mount point of its own.
    /// 5. A second walk from the same root handle, each folder's number
    ///    the one kept; the name opened once more, that one handle
    ///    answering the number kept and lying in the root's volume; and the
    ///    root handle's volume read again.
    /// 6. The root's check again, and the root handle still the one taken.
    ///
    /// A name listed only in another spelling, a name that holds an entry
    /// of another kind, and a folder or the entry outside the root's
    /// volume are answered as soon as they are found. A name is not there
    /// only where its folder does not list it and a look made after that
    /// listing finds nothing, which is answered once the root's check
    /// passed again. Anything that fails, two looks at one name that
    /// disagree, and a difference the second walk or the last check
    /// finds, are no observation. No error is ever answered as absence,
    /// and none as an entry. No handle is kept.
    pub(crate) fn observe_entry(&self, rel: &str, folder: bool) -> EntryObservation {
        let failed = |doing: &str, error: std::io::Error| {
            let context = format!("observing {rel}: {doing}");
            EntryObservation::Unobserved(ChanError::io_with_context(error, context))
        };
        let differs = |how: &str| {
            EntryObservation::Unobserved(ChanError::Io(format!("observing {rel}: {how}")))
        };
        let moved = |root: &Arc<cap_std::fs::Dir>| {
            self.root_changed(rel, root)
                .map(|(_, error)| EntryObservation::Unobserved(error))
        };

        if let Err(error) = self.root_stands() {
            return EntryObservation::Unobserved(error);
        }
        let root = self.dir();
        let root_domain = match self.domain_at("", &*root) {
            Ok(domain) => domain,
            Err(error) => {
                let doing = "reading the volume that holds the workspace root";
                return failed(doing, error);
            }
        };
        let (dirs, leaf) = rel.rsplit_once('/').unwrap_or(("", rel));
        let leaf_name = std::ffi::OsStr::new(leaf);
        let wanted = if folder {
            EntryKind3::Directory
        } else {
            EntryKind3::File
        };

        let (way, numbers) = match self.walk_proved(&root, dirs, leaf, rel, &root_domain) {
            Ok(walked) => walked,
            Err(WalkEnd::Unproved(Unproved::Absent)) => {
                return moved(&root).unwrap_or(EntryObservation::Unproved(Unproved::Absent));
            }
            Err(WalkEnd::Unproved(why)) => return EntryObservation::Unproved(why),
            Err(WalkEnd::Differs(how)) => return differs(how),
            Err(WalkEnd::Failed(doing, error)) => return failed(doing, error),
        };
        let at = match way.into_last(&root) {
            Ok(at) => at,
            Err(error) => return failed("keeping its folder's handle", error),
        };
        let named = match self.number_at(rel, || FileNumber::at(&at, leaf_name)) {
            Ok(Some((named, kind))) if kind == wanted => named,
            Ok(Some(_)) => return EntryObservation::Unproved(Unproved::Kind),
            Ok(None) => {
                let how = "its name was listed and then held nothing";
                return differs(how);
            }
            Err(error) => return failed("looking at its name", error),
        };
        let opened = match self.entry_opened(rel, &at, leaf_name, folder) {
            Ok(Some((held, opened))) if held == named => opened,
            Ok(_) => {
                let how = "its name and the handle it was opened through are two entries";
                return differs(how);
            }
            Err(error) => return failed("opening its name", error),
        };
        match self.domain_at(rel, &opened) {
            Ok(domain) if same_domain(&root_domain, &domain) => {}
            Ok(_) => return EntryObservation::Unproved(Unproved::Domain),
            Err(error) => {
                return failed("reading the volume that holds it", error);
            }
        }
        drop((opened, at));

        if let Err(error) = move_point!(self.root(), rel, ObserveRewalk) {
            return failed("walking to it again", error);
        }
        match self.walk_proved(&root, dirs, leaf, rel, &root_domain) {
            Ok((way, again)) => {
                if again != numbers {
                    let how = "a folder on the way to it is another directory";
                    return differs(how);
                }
                let at = match way.into_last(&root) {
                    Ok(at) => at,
                    Err(error) => {
                        let doing = "keeping its folder's handle again";
                        return failed(doing, error);
                    }
                };
                // The name is opened, not only looked at: a mount put over
                // the entry since the first walk leaves the name its
                // number, and only a handle opened through the name tells
                // where the name leads by now.
                let opened = match self.entry_opened(rel, &at, leaf_name, folder) {
                    Ok(Some((again, opened))) if again == named => opened,
                    Ok(_) => return differs("its name holds another entry"),
                    Err(error) => {
                        return failed("looking at its name again", error);
                    }
                };
                match self.domain_at(rel, &opened) {
                    Ok(domain) if same_domain(&root_domain, &domain) => {}
                    Ok(_) => {
                        let how = "its name leads to another volume than it was found in";
                        return differs(how);
                    }
                    Err(error) => {
                        let doing = "reading the volume its name leads to";
                        return failed(doing, error);
                    }
                }
            }
            Err(WalkEnd::Failed(doing, error)) => return failed(doing, error),
            Err(WalkEnd::Unproved(_) | WalkEnd::Differs(_)) => {
                let how = "the way to it is not what it was when it was found";
                return differs(how);
            }
        }
        match self.domain_at("", &*root) {
            Ok(domain) if same_domain(&root_domain, &domain) => {}
            Ok(_) => {
                let how = "the workspace root answers another volume than it did before the look";
                return differs(how);
            }
            Err(error) => {
                let doing = "reading the volume that holds the workspace root again";
                return failed(doing, error);
            }
        }

        if let Some(moved) = moved(&root) {
            return moved;
        }
        EntryObservation::Found(named)
    }

    /// Open the entry `leaf` names in `at` once, with no link followed and
    /// for its metadata alone ([`crate::file_identity::open_entry_at`]),
    /// and answer the handle with the whole number read from it, in one
    /// [`number_at`](Self::number_at) call for `rel`, the entry's
    /// root-relative path. `Ok(None)` is a name that holds nothing, or
    /// anything but a regular file, or with `folder` anything but a
    /// directory.
    fn entry_opened(
        &self,
        rel: &str,
        at: &cap_std::fs::Dir,
        leaf: &std::ffi::OsStr,
        folder: bool,
    ) -> std::io::Result<Option<(FileNumber, std::fs::File)>> {
        use crate::file_identity::{open_entry_at, EntryAt};
        self.number_at(rel, || {
            let opened = match open_entry_at(at, leaf)? {
                EntryAt::File(opened) if !folder => opened,
                EntryAt::Directory(opened) if folder => opened,
                _ => return Ok(None),
            };
            Ok(Some((FileNumber::of_handle(&opened)?, opened)))
        })
    }

    /// One walk of an observation: from `root` through each folder of
    /// `dirs` to the name `leaf`, whose root-relative path is `rel`. Each
    /// folder passed has its name listed by exact spelling in its own
    /// folder ([`listed`](Self::listed)), its whole number proved
    /// ([`passed_number`](Self::passed_number)) and its volume, read from
    /// the handle this walk passed it through, held to `domain`, the root's
    /// ([`same_domain`]); then the name the walk ended at, the leaf or a
    /// folder that is not there, is listed the same way, and a name its
    /// folder does not list is looked at once more before it is answered
    /// absent. `Ok` is every folder passed and proved and the leaf listed
    /// exactly: the way, and each folder's number, nearest the root first.
    fn walk_proved(
        &self,
        root: &cap_std::fs::Dir,
        dirs: &str,
        leaf: &str,
        rel: &str,
        domain: &RawDomain,
    ) -> std::result::Result<(Way, Vec<FileNumber>), WalkEnd> {
        let way = self
            .pass_way(root, dirs)
            .map_err(|error| WalkEnd::Failed("walking the folders on the way", error))?;
        let mut numbers = Vec::with_capacity(way.passed.len());
        // The folder the next name is in, and how that folder is itself
        // named where it is not the root: its own folder's handle and its
        // root-relative path.
        let mut at = root;
        let mut named = None;
        let mut start = 0;
        for passed in &way.passed {
            let prefix = &dirs[..passed.upto];
            let name = &dirs[start..passed.upto];
            match self.listed(at, named, prefix, name)? {
                Listing::Exact => {}
                Listing::Respelled => return Err(WalkEnd::Unproved(Unproved::Spelling)),
                // The walk found the folder by this name: a listing that
                // holds it in no spelling is a second look that disagrees.
                Listing::Missing => {
                    let how = "a folder on the way was passed through and is not listed";
                    return Err(WalkEnd::Differs(how));
                }
            }
            match self.passed_number(prefix, at, std::ffi::OsStr::new(name), &passed.dir) {
                Ok(Some(number)) => numbers.push(number),
                Ok(None) => {
                    let how = "a folder on the way was passed through and then was none";
                    return Err(WalkEnd::Differs(how));
                }
                Err(error) => {
                    let doing = "reading the number of a folder on the way";
                    return Err(WalkEnd::Failed(doing, error));
                }
            }
            let read = self.domain_at(prefix, &passed.dir).map_err(|error| {
                WalkEnd::Failed("reading the volume that holds a folder on the way", error)
            })?;
            if !same_domain(domain, &read) {
                return Err(WalkEnd::Unproved(Unproved::Domain));
            }
            named = Some((at, prefix));
            at = &passed.dir;
            start = passed.upto + 1;
        }
        let (next_rel, next) = match way.end {
            WayEnd::Whole => (rel, leaf),
            WayEnd::Short => {
                let upto = dirs[start..]
                    .find('/')
                    .map_or(dirs.len(), |slash| start + slash);
                (&dirs[..upto], &dirs[start..upto])
            }
            WayEnd::Blocked => return Err(WalkEnd::Unproved(Unproved::Kind)),
        };
        match (way.end, self.listed(at, named, next_rel, next)?) {
            (WayEnd::Whole, Listing::Exact) => Ok((way, numbers)),
            // A sibling in another case may be a distinct name. Only a
            // lookup tells whether the requested spelling resolves.
            (_, listing @ (Listing::Missing | Listing::Respelled)) => {
                let name = std::ffi::OsStr::new(next);
                match self.number_at(next_rel, || FileNumber::at(at, name)) {
                    Ok(None) => Err(WalkEnd::Unproved(Unproved::Absent)),
                    Ok(Some(_)) if matches!(listing, Listing::Respelled) => {
                        Err(WalkEnd::Unproved(Unproved::Spelling))
                    }
                    Ok(Some(_)) => Err(WalkEnd::Differs(
                        "a name its folder does not list holds an entry",
                    )),
                    Err(error) => {
                        let doing = "looking at a name its folder does not list";
                        Err(WalkEnd::Failed(doing, error))
                    }
                }
            }
            (_, Listing::Exact) => Err(WalkEnd::Differs(
                "a folder on the way held nothing and then was listed",
            )),
        }
    }

    /// The listing proof of one name: how the folder `at` lists `name`,
    /// whose root-relative path is `rel`. The folder is listed entry by
    /// entry, nothing kept, until an entry is `name` byte for byte. `named`
    /// says how `at` is itself named where it is not the root: the handle
    /// of its own folder and its root-relative path, by which a handle that
    /// can list it is opened where `at` cannot
    /// ([`readable`](Self::readable)).
    fn listed(
        &self,
        at: &cap_std::fs::Dir,
        named: Option<(&cap_std::fs::Dir, &str)>,
        rel: &str,
        name: &str,
    ) -> std::result::Result<Listing, WalkEnd> {
        let failed = |error| WalkEnd::Failed("listing a folder on the way", error);
        let readable = self.readable(at, named)?;
        let at = readable.as_ref().unwrap_or(at);
        let entries = move_point!(self.root(), rel, ObserveList).and_then(|()| at.entries());
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => return Err(failed(error)),
        };
        let folded = name.to_lowercase();
        let mut respelled = false;
        for entry in entries {
            let listed = entry.map_err(failed)?.file_name();
            if listed.as_os_str() == std::ffi::OsStr::new(name) {
                return Ok(Listing::Exact);
            }
            respelled |= listed
                .to_str()
                .is_some_and(|listed| listed.to_lowercase() == folded);
        }
        Ok(if respelled {
            Listing::Respelled
        } else {
            Listing::Missing
        })
    }

    /// A handle that can list the folder `at`, where `at` itself cannot:
    /// on Linux, Android and FreeBSD a walk passes a folder through a handle
    /// that searches it and cannot list it, so the folder is opened again
    /// to be read, by its name in its own folder (`named`: that folder's
    /// handle and the root-relative path of `at`), and only as the
    /// directory `at` holds ([`crate::file_identity::open_dir_at`]). `None`
    /// where `at` lists itself: the root, and every folder on the other
    /// platforms, whose walk passes each folder through a handle that reads
    /// it.
    fn readable(
        &self,
        at: &cap_std::fs::Dir,
        named: Option<(&cap_std::fs::Dir, &str)>,
    ) -> std::result::Result<Option<cap_std::fs::Dir>, WalkEnd> {
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        {
            let Some((folder, prefix)) = named else {
                return Ok(None);
            };
            let failed = |error| WalkEnd::Failed("opening a folder on the way to list it", error);
            move_point!(self.root(), prefix, ObserveOpenDir).map_err(failed)?;
            let node = crate::file_identity::dir_node(at).map_err(failed)?;
            let own = prefix.rsplit('/').next().unwrap_or(prefix);
            let opened = crate::file_identity::open_dir_at(folder, std::ffi::OsStr::new(own), node);
            match opened.map_err(failed)? {
                Some(dir) => Ok(Some(dir)),
                None => Err(WalkEnd::Differs(
                    "a folder on the way was replaced while it was walked",
                )),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
        {
            let _ = (at, named);
            Ok(None)
        }
    }

    /// Look at the file `rel` names as one side of a choice ([`DiskSide`]),
    /// through one handle, as [`look`](Self::look) looks: the root checked
    /// first, the name classified by a look in its opened folder that
    /// follows no link, and a regular file opened without following a link
    /// and without blocking. An entry that is not a regular file is refused
    /// from that metadata, nothing opened. The handle's identity (node,
    /// length, modification and change time) is read before the first byte
    /// and again after the last; within the look's bound the file is read
    /// whole through the handle, and past it nothing is read and the handle
    /// is kept. Every refusal carries the error the editable-text read with
    /// its stat ([`read_text_with_stat`](Self::read_text_with_stat)) gives
    /// the same entry, and whether a file at a name typed as nothing is
    /// text is decided from its first bytes as read, with no second open.
    pub(crate) fn classify_side(&self, rel: &str) -> DiskSide {
        use std::io::Read;

        if let Err(error) = self.ensure_root_available() {
            return side_root_unanswered(error);
        }
        let (dir, rel_path) = match self.resolve_io(rel) {
            Ok(resolved) => resolved,
            Err(error) => return refused_side(rel, error, None),
        };
        let Some(leaf) = rel_path.file_name() else {
            return refused_side(rel, ChanError::PathEmpty, None);
        };
        let folder = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => dir.open_dir(parent),
            None => dir.try_clone(),
        };
        let folder = match folder {
            Ok(folder) => folder,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.side_absent(map_cap_err(error, &rel_path));
            }
            Err(error) => return refused_side(rel, map_cap_err(error, &rel_path), None),
        };
        #[cfg(unix)]
        let way = way_to(&dir, &rel_path, &folder);
        let named = match folder.symlink_metadata(leaf) {
            Ok(named) => named,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.side_absent(map_cap_err(error, &rel_path));
            }
            Err(error) if is_transport_error(&error) => {
                return DiskSide::NoLook(map_cap_err(error, &rel_path));
            }
            Err(error) => return refused_side(rel, map_cap_err(error, &rel_path), None),
        };
        if let Err(error) = regular_file(&named, &rel_path) {
            return refused_side(rel, error, Some(file_stat_from_cap(&named)));
        }
        let mut file = match open_to_look(&folder, leaf) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.side_absent(map_cap_err(error, &rel_path));
            }
            Err(error) => {
                return DiskSide::Inaccessible {
                    error: refused_as_text(rel, ChanError::from(error)),
                    stat: file_stat_from_cap(&named),
                }
            }
        };
        #[cfg(any(test, feature = "test-hooks"))]
        read_counts::add(&self.root_path.join(rel), read_counts::Count::SideOpen, 1);
        let first = match self.look_stat(&file, rel, LookStat::First) {
            Ok(first) => first,
            Err(error) => return side_stat_failed(error, &rel_path, file_stat_from_cap(&named)),
        };
        // Taken before the first byte is read, as the look takes it.
        let changed = match self.look_change_time(&file, &first, rel, LookStat::First) {
            Ok(changed) => changed,
            Err(error) => return side_stat_failed(error, &rel_path, file_stat_from_cap(&first)),
        };
        let stat = file_stat_from_cap(&first);
        if let Err(error) = regular_file(&first, &rel_path) {
            return refused_side(rel, error, Some(stat));
        }
        let id = match crate::file_identity::file_of_open(&file, &first) {
            Ok(Some(id)) => id,
            // The handle's file information no longer agrees with its stat.
            Ok(None) => return changed_while_looked_at(rel),
            Err(error) => return side_stat_failed(error, &rel_path, stat),
        };
        let bound = crate::workspace::RECOVERY_RECORD_LIMIT;
        if stat.size > bound {
            return DiskSide::Past(PastSide {
                rel: rel.to_string(),
                stat,
                id,
                file,
                folder,
                leaf: leaf.to_os_string(),
            });
        }
        let mut bytes = Vec::with_capacity(usize::try_from(stat.size).unwrap_or(0));
        let read = file.by_ref().take(bound + 1).read_to_end(&mut bytes);
        #[cfg(any(test, feature = "test-hooks"))]
        read_counts::add(
            &self.root_path.join(rel),
            read_counts::Count::SideBytes,
            bytes.len() as u64,
        );
        if let Err(error) = read {
            return DiskSide::Inaccessible {
                error: refused_as_text(rel, ChanError::from(error)),
                stat,
            };
        }
        let second = match self.look_stat(&file, rel, LookStat::Second) {
            Ok(second) => second,
            Err(error) => return side_stat_failed(error, &rel_path, stat),
        };
        let changed_since = match self.look_change_time(&file, &second, rel, LookStat::Second) {
            Ok(now) => now != changed,
            Err(error) => return side_stat_failed(error, &rel_path, stat),
        };
        let after = match crate::file_identity::file_of_open(&file, &second) {
            Ok(after) => after,
            Err(error) => return side_stat_failed(error, &rel_path, stat),
        };
        if changed_since || after != Some(id) {
            return changed_while_looked_at(rel);
        }
        if bytes.len() as u64 != stat.size {
            return DiskSide::Inaccessible {
                error: ChanError::Io(format!(
                    "{rel} gave {} bytes where its stat announced {}",
                    bytes.len(),
                    stat.size
                )),
                stat,
            };
        }
        let words = text_read_words(rel, &bytes);
        let sha256 = {
            use sha2::{Digest, Sha256};
            Sha256::digest(&bytes).into()
        };
        DiskSide::Within(ReadSide {
            looked: Box::new(LookedFile {
                rel: rel.to_string(),
                bytes,
                sha256,
                stat,
                file,
                folder,
                leaf: leaf.to_os_string(),
                id,
                #[cfg(unix)]
                root: dir,
                #[cfg(unix)]
                root_path: self.root_path.clone(),
                #[cfg(unix)]
                way,
                top: self.climb_top(),
            }),
            id,
            words,
        })
    }

    /// A side's answer for a name found absent: absent while the root still
    /// answers, and the root's own answer otherwise.
    fn side_absent(&self, error: ChanError) -> DiskSide {
        match self.ensure_root_available() {
            Ok(()) => DiskSide::Absent(error),
            Err(lost) => side_root_unanswered(lost),
        }
    }

    /// Classify the path `rel` again by its metadata alone
    /// ([`DiskSide::reclassify`]): one look at the name through the
    /// sandbox, as [`classify_workspace_path`](Self::classify_workspace_path)
    /// looks, that follows no link and keeps the raw metadata, Windows
    /// reparse attributes included. Nothing is opened and nothing is read.
    pub(crate) fn reclassify_side(&self, rel: &str) -> Reclassified {
        let rel_path = match self.rel(rel) {
            Ok(rel_path) => rel_path,
            Err(error) => return Reclassified::Refused(refused_as_text(rel, error)),
        };
        let named = match self.dir().symlink_metadata(&rel_path) {
            Ok(named) => named,
            Err(error) => {
                return Reclassified::Refused(refused_as_text(rel, map_cap_err(error, &rel_path)))
            }
        };
        match regular_file(&named, &rel_path) {
            Ok(()) => Reclassified::File,
            Err(error) => Reclassified::Refused(refused_as_text(rel, error)),
        }
    }

    /// A stat of the handle a look reads through, met by the test hook set
    /// for `rel` and `at` first ([`look_hooks`]).
    fn look_stat(
        &self,
        file: &cap_std::fs::File,
        rel: &str,
        at: LookStat,
    ) -> std::io::Result<cap_std::fs::Metadata> {
        #[cfg(any(test, feature = "test-hooks"))]
        look_hooks::run(&self.root_path.join(rel), at)?;
        #[cfg(not(any(test, feature = "test-hooks")))]
        let _ = (rel, at);
        file.metadata()
    }

    /// The change time of the handle a look reads through, `meta` being the
    /// stat the look just took ([`change_time_queried`]), met by the test
    /// hook set for `rel` and `at` first ([`look_hooks`]). A query that
    /// fails is the error, which the look answers as that stat's failure:
    /// two failed queries would otherwise compare equal, as two samples of
    /// a file nothing changed do.
    fn look_change_time(
        &self,
        file: &cap_std::fs::File,
        meta: &cap_std::fs::Metadata,
        rel: &str,
        at: LookStat,
    ) -> std::io::Result<Option<(i64, i64)>> {
        #[cfg(any(test, feature = "test-hooks"))]
        look_hooks::run_change_time(&self.root_path.join(rel), at)?;
        #[cfg(not(any(test, feature = "test-hooks")))]
        let _ = (rel, at);
        change_time_queried(file, meta)
    }

    /// The change time of the handle the chunked read reads through, `meta`
    /// being the stat it just took ([`change_time_queried`]), met by the test
    /// hook set for `rel` and `at` first ([`look_hooks`]). A query that fails
    /// is the error, which the read answers as that stat's failure: two
    /// failed queries would otherwise compare equal, as two samples of a file
    /// nothing changed do.
    fn chunked_read_change_time(
        &self,
        file: &cap_std::fs::File,
        meta: &cap_std::fs::Metadata,
        rel: &str,
        at: LookStat,
    ) -> std::io::Result<Option<(i64, i64)>> {
        #[cfg(any(test, feature = "test-hooks"))]
        look_hooks::run_chunked_read_change_time(&self.root_path.join(rel), at)?;
        #[cfg(not(any(test, feature = "test-hooks")))]
        let _ = (rel, at);
        change_time_queried(file, meta)
    }

    /// Atomically write UTF-8 text.
    pub(crate) fn write_text(&self, rel: &str, content: &str) -> Result<()> {
        self.write_atomic_stream(rel, AtomicWriteKind::Text, |sink| {
            sink.write_chunk(content.as_bytes())
        })
        .map(|_| ())
    }

    /// [`write_text`](Self::write_text), answering beside a failure whether
    /// the name may hold anything of the write as
    /// [`write_atomic_stream_reported`](Self::write_atomic_stream_reported)
    /// answers it, with the file's folder alone synced after the
    /// publication ([`fs_ops::Durability::Folder`]), as `write_text` syncs
    /// it.
    pub(crate) fn write_text_reported(
        &self,
        rel: &str,
        content: &str,
    ) -> std::result::Result<(), fs_ops::WriteFailure> {
        self.write_atomic_stream_reported(
            rel,
            AtomicWriteKind::Text,
            fs_ops::Publication::Replace,
            fs_ops::Durability::Folder,
            |sink| sink.write_chunk(content.as_bytes()),
        )
        .map(|_| ())
    }

    /// CAS write against the mtime token and optional last-observed bytes.
    /// A write that expects no file publishes only where none is, by the
    /// rename that refuses an existing name, so a file put at the path after
    /// the look below keeps its name and the write is the conflict naming
    /// its time.
    pub(crate) fn write_text_if_unchanged(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> Result<()> {
        self.write_text_if_unchanged_as(
            rel,
            expected_mtime_ns,
            expected_disk,
            content,
            fs_ops::Durability::Folder,
        )
        .map(|_| ())
        .map_err(|failure| failure.error)
    }

    /// [`write_text_if_unchanged`](Self::write_text_if_unchanged), answering
    /// the file's stat taken after the write, and beside a failure whether
    /// the name may hold anything of the write. The gates, the
    /// compare-and-swap's refusal and every step up to the publication call
    /// published nothing ([`fs_ops::Published::No`]), and so did a
    /// create-only publication whose name was taken; any other failure of
    /// that call, and every failure after it, may follow a published name
    /// ([`fs_ops::Published::Unknown`]).
    ///
    /// After the file's folder it syncs every directory above it up to and
    /// with the root ([`fs_ops::Durability::ToTop`], from the folder the
    /// file was named in): a climb that does not meet the root, a sync of
    /// one of them that fails, and a second climb after the last sync that
    /// does not meet the directories synced, by identity and in order
    /// ([`fs_ops::climb_still_meets`]), is a failure after the publication.
    pub(crate) fn write_text_if_unchanged_reported(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        self.write_text_if_unchanged_as(
            rel,
            expected_mtime_ns,
            expected_disk,
            content,
            fs_ops::Durability::ToTop(self.climb_top()),
        )
    }

    /// [`publish_staged_text_judged`](Self::publish_staged_text_judged)
    /// with no staged write: after the same checks of `text`, a temporary is
    /// staged beside the target as
    /// [`stage_atomic_stream`](Self::stage_atomic_stream) stages a text body
    /// (its gates and preflight, a refusal of which published nothing), and
    /// the publication ends as there, with the same answers.
    pub(crate) fn write_text_judged_reported(
        &self,
        rel: &str,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        self.judged_text_gates(rel, &judgment, text)?;
        let staged = self
            .stage_atomic_stream(rel, AtomicWriteKind::Text, |_| Ok(()))
            .map_err(fs_ops::WriteFailure::none)?;
        self.publish_text_judged(
            staged,
            judgment,
            text,
            fs_ops::Durability::ToTop(self.climb_top()),
        )
    }

    /// [`write_text_judged_reported`](Self::write_text_judged_reported),
    /// answering beside the file's stat the whole number of the file the
    /// name holds once the publication and its syncs are done, where that
    /// file is proved to be the one this call published
    /// ([`publish_text_judged_numbered`](Self::publish_text_judged_numbered)).
    pub(crate) fn write_text_judged_numbered(
        &self,
        rel: &str,
        judgment: FileJudgment,
        text: &str,
    ) -> std::result::Result<(FileStat, Option<FileNumber>), fs_ops::WriteFailure> {
        self.judged_text_gates(rel, &judgment, text)?;
        let staged = self
            .stage_atomic_stream(rel, AtomicWriteKind::Text, |_| Ok(()))
            .map_err(fs_ops::WriteFailure::none)?;
        self.publish_text_judged_numbered(
            staged,
            judgment,
            text,
            fs_ops::Durability::ToTop(self.climb_top()),
        )
    }

    /// The conditional text write of
    /// [`write_text_if_unchanged_reported`](Self::write_text_if_unchanged_reported),
    /// with `durability` saying what is synced after the file's folder.
    fn write_text_if_unchanged_as(
        &self,
        rel: &str,
        expected_mtime_ns: Option<i64>,
        expected_disk: Option<&str>,
        content: &str,
        durability: fs_ops::Durability,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        use fs_ops::WriteFailure;
        if !self.editable_text_gate(rel) {
            return Err(WriteFailure::none(ChanError::NotEditableText(
                rel.to_string(),
            )));
        }
        let writable = self.ensure_writable(rel).map_err(WriteFailure::none)?;
        let (current, size) = match writable.stat.as_ref() {
            Some(stat) => (stat.mtime_ns, Some(stat.size)),
            None => (None, None),
        };
        let conflict = match (expected_mtime_ns, size) {
            (None, None) => false,
            (Some(m), Some(size)) => {
                current != Some(m) || !self.disk_still_holds(rel, size, expected_disk)
            }
            _ => true,
        };
        if conflict {
            return Err(WriteFailure::none(ChanError::WriteConflict {
                current_mtime_ns: current,
            }));
        }
        let publication = match expected_mtime_ns {
            None => fs_ops::Publication::CreateOnly,
            Some(_) => fs_ops::Publication::Replace,
        };
        self.write_atomic_stream_reported(
            rel,
            AtomicWriteKind::Text,
            publication,
            durability,
            |sink| {
                #[cfg(any(test, feature = "test-hooks"))]
                crate::workspace::cas_write_hooks::run(&self.root_path.join(rel));
                sink.write_chunk(content.as_bytes())
            },
        )
    }

    /// Whether the file still carries exactly the bytes a CAS caller last
    /// observed, `size` being the length the write's look at the name
    /// found. No belief to check means nothing to contradict, so the mtime
    /// stands alone. A size other than the belief's length answers false
    /// with nothing opened or read. Otherwise the name is opened once
    /// through its folder as a look opens it, following no final symlink
    /// and never blocking on a FIFO, only a regular file is read, and at
    /// most one byte past the belief's length is read through that handle:
    /// the file holds only for exactly the belief's bytes followed by its
    /// end. The bytes are compared, not a decoded text. The bound holds
    /// whatever the file has become since the look, a far larger file or
    /// one grown in place past the belief, so another program's file costs
    /// the write a few bytes read, never a whole read that a caller holding
    /// its own locks across the write would wait on. An open, a stat or a
    /// read that fails answers false: a write that cannot be shown to be
    /// safe is refused rather than risked.
    fn disk_still_holds(&self, rel: &str, size: u64, expected_disk: Option<&str>) -> bool {
        use std::io::Read;
        let Some(expected) = expected_disk.map(str::as_bytes) else {
            return true;
        };
        if size != expected.len() as u64 {
            return false;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        read_counts::run_after_size_check(&self.root_path.join(rel));
        let Ok((dir, rel_path)) = self.resolve_io(rel) else {
            return false;
        };
        let Some(leaf) = rel_path.file_name() else {
            return false;
        };
        let folder = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => dir.open_dir(parent),
            None => dir.try_clone(),
        };
        let Ok(file) = folder.and_then(|folder| open_to_look(&folder, leaf)) else {
            return false;
        };
        if !file
            .metadata()
            .is_ok_and(|meta| regular_file(&meta, &rel_path).is_ok())
        {
            return false;
        }
        let bound = (expected.len() as u64).saturating_add(1);
        let mut bytes = Vec::with_capacity(expected.len().saturating_add(1));
        let read = file.take(bound).read_to_end(&mut bytes);
        #[cfg(any(test, feature = "test-hooks"))]
        read_counts::add(
            &self.root_path.join(rel),
            read_counts::Count::BaselineBytes,
            bytes.len() as u64,
        );
        read.is_ok() && bytes == expected
    }

    /// Atomically write raw bytes.
    pub(crate) fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.write_atomic_stream(rel, AtomicWriteKind::Bytes, |sink| {
            sink.write_chunk(content)
        })
        .map(|_| ())
    }

    /// Create `rel` holding `content`, only where nothing has its name. The
    /// bytes are written and synced in a temporary beside the target, which
    /// then takes the name by the rename, link or exclusive copy that
    /// refuses an existing destination ([`crate::no_replace::publish`]), so
    /// this works on a filesystem without hard links too. An entry at the
    /// name, there before the call or put there meanwhile, is kept and the
    /// answer is `PathAlreadyExists`, which callers read as "try another
    /// name". Bytes bound for an editable text name must be UTF-8.
    pub(crate) fn create_bytes(&self, rel: &str, content: &[u8]) -> Result<()> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        match dir.symlink_metadata(&rel_path) {
            Ok(_) => return Err(ChanError::PathAlreadyExists(rel.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(map_cap_err(e, &rel_path)),
        }
        let result = fs_ops::create_stream_in(
            &dir,
            &rel_path,
            AtomicWriteKind::Bytes,
            self.transfer_max_bytes,
            fs_ops::is_editable_text(rel),
            &self.publish_point(rel),
            |sink| sink.write_chunk(content),
        );
        self.ensure_root_available()?;
        result
    }

    /// True iff `rel` resolves under the root to a regular file.
    pub(crate) fn exists(&self, rel: &str) -> bool {
        self.try_exists(rel).unwrap_or(false)
    }

    /// `Ok(false)` means the name is missing or its entry is not a regular
    /// file, including a symlink. Keep other lookup errors distinct so a
    /// caller does not discard session state on a failed lookup. Recognized
    /// Unix transport errors become [`ChanError::RootUnavailable`].
    pub(crate) fn try_exists(&self, rel: &str) -> Result<bool> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        match dir.symlink_metadata(&rel_path) {
            Ok(m) => Ok(m.is_file() && !m.file_type().is_symlink()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) if is_transport_error(&error) => Err(ChanError::RootUnavailable {
                path: self.root_path.join(&rel_path),
                reason: error.to_string(),
            }),
            Err(error) => Err(map_cap_err(error, &rel_path)),
        }
    }

    /// True iff `rel` resolves under the root to a directory.
    pub(crate) fn is_dir(&self, rel: &str) -> bool {
        let Ok((dir, rel_path)) = self.resolve_io(rel) else {
            return false;
        };
        match dir.symlink_metadata(&rel_path) {
            Ok(m) => m.is_dir(),
            Err(_) => false,
        }
    }

    /// Read only the stored link target through the capability sandbox.
    pub(crate) fn read_link_contents(&self, rel: &str) -> Result<std::path::PathBuf> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        dir.read_link_contents(&rel_path)
            .map_err(|e| map_cap_err(e, &rel_path))
    }

    /// Lstat `rel` into a `FileStat`.
    pub(crate) fn stat(&self, rel: &str) -> Result<FileStat> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        Ok(FileStat {
            size: if meta.is_dir() { 0 } else { meta.len() },
            mtime: mtime_secs_cap(&meta),
            mtime_ns: mtime_ns_cap(&meta),
            is_dir: meta.is_dir(),
        })
    }

    /// One-level listing with the workspace posture: top-level `.chan` /
    /// `.git` and atomic-write temporaries hidden, non-UTF-8 names carried
    /// lossily.
    pub(crate) fn list(&self, rel: &str) -> Result<Vec<DirEntry>> {
        self.list_with(
            rel,
            ListPolicy {
                hide_internal_top_level: true,
                skip_non_utf8: false,
            },
        )
    }

    /// One-level listing under an explicit owner policy; see [`ListPolicy`].
    /// An entry that cannot be read is logged and skipped.
    pub(crate) fn list_with(&self, rel: &str, policy: ListPolicy) -> Result<Vec<DirEntry>> {
        self.list_counted(rel, policy).map(|listed| listed.entries)
    }

    /// [`list_with`](Self::list_with), counting the entries it skipped
    /// because they could not be read: an entry error, or a type that could
    /// not be read. A name the policy skips is not counted.
    pub(crate) fn list_counted(&self, rel: &str, policy: ListPolicy) -> Result<Listed> {
        self.list_entries(None, rel, policy, true)
    }

    /// [`list_counted`](Self::list_counted) that skips no name of the atomic
    /// writer's reserved namespace, for a tree whose own names may begin with
    /// its prefix and whose owner tells the writer's temporaries apart by
    /// their exact shape ([`fs_ops::is_made_temp_name`]): the editor-session
    /// store's. List the handle its no-follow walk opened, even when the
    /// store-relative path is too long to open in a single call.
    pub(crate) fn list_counted_keeping_reserved(
        &self,
        folder: &cap_std::fs::Dir,
        rel: &str,
        policy: ListPolicy,
    ) -> Result<Listed> {
        self.list_entries(Some(folder), rel, policy, false)
    }

    /// The listing of both, skipping every name of the reserved namespace
    /// where `hide_reserved` says so.
    fn list_entries(
        &self,
        folder: Option<&cap_std::fs::Dir>,
        rel: &str,
        policy: ListPolicy,
        hide_reserved: bool,
    ) -> Result<Listed> {
        let at_root = rel.is_empty() || rel == "." || rel == "/";
        // A `.Drafts/` in the user root is ordinary user content.
        let rel_path = if at_root { None } else { Some(self.rel(rel)?) };
        let read = match (folder, &rel_path) {
            (Some(folder), _) => folder.entries(),
            (None, None) => self.dir().read_dir("."),
            (None, Some(rel_path)) => self.dir().read_dir(rel_path),
        }
        .map_err(ChanError::from)?;
        #[cfg(any(test, feature = "test-hooks"))]
        let failing = list_entry_faults::failing(&match &rel_path {
            None => self.root_path.clone(),
            Some(rel_path) => self.root_path.join(rel_path),
        });
        let mut out = Vec::new();
        let mut skipped = 0usize;
        let mut unread = 0usize;
        for entry in read {
            if out.len() >= fs_ops::LIST_DIR_LIMIT {
                return Err(ChanError::ListingTooLarge {
                    observed: out.len(),
                    limit: fs_ops::LIST_DIR_LIMIT,
                });
            }
            #[cfg(any(test, feature = "test-hooks"))]
            let entry = match entry {
                Ok(_) if failing == Some(list_entry_faults::Fault::Entry) => {
                    Err(std::io::Error::other("injected listing entry failure"))
                }
                entry => entry,
            };
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(?rel, ?e, "list: read_dir entry error; skipping");
                    skipped += 1;
                    unread += 1;
                    continue;
                }
            };
            let name = match entry.file_name().to_str() {
                Some(name) => name.to_owned(),
                // A lossy alias cannot round-trip through the wire and can
                // collide with a real UTF-8 name, so an owner that speaks
                // strict UTF-8 paths skips the entry instead of aliasing it.
                None if policy.skip_non_utf8 => {
                    skipped += 1;
                    continue;
                }
                None => entry.file_name().to_string_lossy().into_owned(),
            };
            if policy.hide_internal_top_level && at_root && (name == ".chan" || name == ".git") {
                continue;
            }
            // An atomic write's temporary sits beside its target until it is
            // renamed over it, so a listing taken mid-write (an upload in
            // progress) or after an interrupted one would otherwise show it.
            if hide_reserved && fs_ops::is_atomic_write_temp_name(&name) {
                continue;
            }
            let ft = entry.file_type();
            #[cfg(any(test, feature = "test-hooks"))]
            let ft = match ft {
                Ok(_) if failing == Some(list_entry_faults::Fault::Type) => {
                    Err(std::io::Error::other("injected listing type failure"))
                }
                ft => ft,
            };
            let ft = match ft {
                Ok(ft) => ft,
                Err(e) => {
                    tracing::warn!(?rel, ?name, ?e, "list: file_type failed; skipping");
                    skipped += 1;
                    unread += 1;
                    continue;
                }
            };
            if !(ft.is_dir() || ft.is_symlink() || ft.is_file()) {
                continue;
            }
            out.push(DirEntry {
                name,
                is_dir: ft.is_dir(),
            });
        }
        if skipped > 0 {
            tracing::warn!(
                ?rel,
                skipped,
                returned = out.len(),
                "list: directory listing partial",
            );
        }
        Ok(Listed {
            entries: out,
            unread,
        })
    }

    /// Move the live entry at the validated root-relative path `from` to
    /// `to`, refusing an existing destination at the syscall rather than by
    /// an earlier check, so a destination created after the caller's check
    /// is never replaced ([`crate::no_replace::move_entry`]). When the move
    /// had already taken the source from its name before it was refused,
    /// the source is put back first.
    pub(crate) fn move_entry(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> std::result::Result<(), MoveRefused> {
        crate::no_replace::move_entry(&self.dir(), from, to)
            .map_err(|error| self.settle_move(from, error))
    }

    /// Take the live regular file at `from` to a private name in its own
    /// folder, where nothing lists, copies or indexes it, and answer that
    /// root-relative name ([`crate::no_replace::move_aside`]).
    /// [`put_back`](Self::put_back) gives it a visible name again.
    pub(crate) fn move_aside(
        &self,
        from: &std::path::Path,
    ) -> std::result::Result<std::path::PathBuf, MoveRefused> {
        crate::no_replace::move_aside(&self.dir(), from)
            .map_err(|error| self.settle_move(from, error))
    }

    /// Put back a source a refused move left under a private name, and say
    /// why the move was refused.
    fn settle_move(
        &self,
        from: &std::path::Path,
        error: crate::no_replace::MoveError,
    ) -> MoveRefused {
        use crate::no_replace::Refusal;

        let crate::no_replace::MoveError { refusal, detached } = error;
        let kept_beside = match detached {
            None => None,
            Some(hidden) => match self.put_back(&hidden, from) {
                Ok(PutBack::AtName) => None,
                Ok(PutBack::Beside(beside)) => Some(beside),
                Err(error) => {
                    return MoveRefused::Other(ChanError::io_with_context(
                        error,
                        format!(
                            "{} was moved aside to {} and could not be put back",
                            from.display(),
                            hidden.display()
                        ),
                    ));
                }
            },
        };
        let refused = match refusal {
            Refusal::Io(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return MoveRefused::Taken { kept_beside };
            }
            Refusal::Io(error) => MoveRefused::Io(error),
            Refusal::Unsupported => MoveRefused::Other(ChanError::NoReplaceUnsupported {
                path: from.to_path_buf(),
            }),
            Refusal::Special => {
                let at = kept_beside.as_deref().map_or(from, std::path::Path::new);
                let kind = self
                    .dir()
                    .symlink_metadata(at)
                    .map(|meta| describe_cap_file_kind(&meta.file_type()).to_string())
                    .unwrap_or_else(|_| "special file".to_string());
                MoveRefused::Other(ChanError::SpecialFile {
                    kind,
                    path: self.root_path.join(from),
                })
            }
        };
        match kept_beside {
            None => refused,
            // The source's own name was taken while it was aside, so it is
            // not where the caller left it: the answer has to say where.
            Some(beside) => MoveRefused::Other(ChanError::Io(format!(
                "{} was not moved ({}); its name was taken meanwhile and it is kept as {beside}",
                from.display(),
                refused.into_error(&fs_ops::rel_path_text(from)),
            ))),
        }
    }

    /// Give the entry under the private name `hidden` the name `rel_path`
    /// back, or, when another entry took that name meanwhile, the first free
    /// `<stem> copy<ext>` name beside it. Nothing at any name is replaced,
    /// and the entry keeps its inode
    /// ([`crate::no_replace::publish_inode`]), so a program that has it open
    /// keeps writing the file that gets the name. On an error the entry is
    /// still under `hidden`.
    pub(crate) fn put_back(
        &self,
        hidden: &std::path::Path,
        rel_path: &std::path::Path,
    ) -> std::io::Result<PutBack> {
        use std::io::{Error, ErrorKind};

        let dir = self.dir();
        match crate::no_replace::publish_inode(&dir, hidden, rel_path) {
            Ok(()) => return Ok(PutBack::AtName),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let rel = fs_ops::rel_path_text(rel_path);
        let folder = rel_path
            .parent()
            .map(fs_ops::rel_path_text)
            .unwrap_or_default();
        let leaf = rel_path
            .file_name()
            .and_then(|leaf| leaf.to_str())
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "path has no final name"))?;
        for _ in 0..PUT_BACK_ATTEMPTS {
            let beside = self
                .resolve_free_name(&folder, leaf)
                .map_err(|error| Error::other(error.to_string()))?;
            match crate::no_replace::publish_inode(&dir, hidden, std::path::Path::new(&beside)) {
                Ok(()) if beside == rel => return Ok(PutBack::AtName),
                Ok(()) => return Ok(PutBack::Beside(beside)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(Error::new(
            ErrorKind::AlreadyExists,
            "every name tried beside it was taken",
        ))
    }

    /// Create `rel` as a new editable text file. The preflight matches
    /// [`ensure_writable`](Self::ensure_writable): the root is checked (and a
    /// remount adopted) before anything is created, and a path that resolves
    /// outside the root is `SymlinkEscape`; an entry already at the path,
    /// whatever it holds, is `PathAlreadyExists`, before the editable-text
    /// gate is asked of a free name, which refuses one that is not text by
    /// its name as `NotEditableText`. An empty file is then made by an
    /// exclusive create, after the `judged_publish_hooks` hook of `rel` runs
    /// and only while the root path still names the root handle the create
    /// resolved ([`root_path_names`](Self::root_path_names)), as
    /// [`create_dir_new`](Self::create_dir_new) makes its leaf: where it
    /// does not, nothing is made and the answer is a write's
    /// ([`settle`](Self::settle)). The folders above it are made before that
    /// look. Content is never written over a claim: it is
    /// written and synced in a temporary beside the target, which takes the
    /// name only where nothing has it ([`fs_ops::Publication::CreateNew`]),
    /// so a reader sees no file or the whole content, except where the
    /// filesystem has neither a rename that refuses an existing destination
    /// nor hard links: there the content is copied in place into a file made
    /// by an exclusive create, and a reader can see a prefix of it. Either
    /// way an entry that took the name after the preflight, however
    /// recently, is kept untouched and the answer is `PathAlreadyExists`;
    /// content whose folder is not the one the path names when it publishes
    /// is [`ChanError::WriteConflict`]. Empty or not, a file made through
    /// the root handle after the root path stopped naming it is not reported
    /// as made: the create answers what
    /// [`ensure_root_available`](Self::ensure_root_available) says of the
    /// root.
    pub(crate) fn create_text_new(&self, rel: &str, content: &str) -> Result<()> {
        // A capability directory can outlive a root renamed or unlinked away.
        // Never create parents or claim a name inside that unreachable
        // directory, and let a remount be adopted before the handle is used.
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        // Resolving the leaf is what names an escaping parent symlink: the
        // parent chain below answers a plain "File exists" for it.
        match dir.symlink_metadata(&rel_path) {
            Ok(_) => return Err(ChanError::PathAlreadyExists(rel.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        if !self.editable_text_gate(rel) {
            return Err(ChanError::NotEditableText(rel.to_string()));
        }
        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                dir.create_dir_all(parent)
                    .map_err(|error| map_cap_err(error, &rel_path))?;
            }
        }
        if content.is_empty() {
            (self.publish_step(rel))();
            // The root handle reaches its tree however that tree was moved,
            // so a name claimed through it once the root path names another
            // directory would land outside the root.
            match self.root_path_names(&dir) {
                Ok(true) => {}
                named => return self.settle(rel, named),
            }
            let mut options = cap_std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(all(test, unix))]
            create_claim::reached();
            match dir.open_with(&rel_path, &options) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(ChanError::PathAlreadyExists(rel.to_string()));
                }
                Err(error) => return Err(map_cap_err(error, &rel_path)),
            }
            // The root can still move between the look and the claim.
            return self.ensure_root_available();
        }
        let result = fs_ops::create_stream_in(
            &dir,
            &rel_path,
            AtomicWriteKind::Text,
            semantic_write_budget(None),
            true,
            &self.publish_point(rel),
            |sink| sink.write_chunk(content.as_bytes()),
        );
        // A create that completed through the retained capability after the
        // root's pathname went away is not reported as made.
        self.ensure_root_available()?;
        result
    }

    /// [`create_text_new`](Self::create_text_new) into the folder `rel`
    /// names, which must exist, with no folder made: the same look at the
    /// name and editable-text gate ([`creatable_name`](Self::creatable_name)),
    /// then the folder, opened once ([`existing_folder`]), a missing one
    /// being [`ChanError::NotFound`] with nothing made. An empty file is
    /// made by an exclusive create through that folder's handle after the
    /// `judged_publish_hooks` hook of `rel` runs and only while the root
    /// path still names the root handle and the path still names that
    /// folder ([`fs_ops::named_folder`]), the write conflict where it names
    /// another or none; content is written and synced in a temporary in
    /// that folder and takes the name only where nothing has it, only
    /// while the path still names the folder
    /// ([`fs_ops::stream_and_publish_into`]). The answers are
    /// `create_text_new`'s.
    pub(crate) fn create_text_in_existing(&self, rel: &str, content: &str) -> Result<()> {
        self.create_text_in_existing_reported(rel, content)
            .map_err(|failure| failure.error)
    }

    /// [`create_text_in_existing`](Self::create_text_in_existing), answering
    /// beside a failure whether the name may hold anything of the create.
    /// Every failure before the name is claimed (the root's first check,
    /// the look at the name and the gate, the folder's open, the empty
    /// file's publish step and its looks at the root and the folder) is
    /// [`fs_ops::Published::No`], and
    /// so is a claim refused because the name is taken. Any other failure
    /// of the empty file's exclusive create is [`fs_ops::Published::Unknown`],
    /// since an open that creates can fail after it made the entry, and so
    /// is the root's check after it. Content's publication answers for
    /// itself, and the root's check after it is `Unknown`; a failed
    /// publication whose root is lost by then answers the root's loss with
    /// the publication's own status.
    pub(crate) fn create_text_in_existing_reported(
        &self,
        rel: &str,
        content: &str,
    ) -> std::result::Result<(), fs_ops::WriteFailure> {
        use fs_ops::WriteFailure;
        let rel_path = self
            .creatable_name(rel, AtomicWriteKind::Text)
            .map_err(WriteFailure::none)?;
        let dir = self.dir();
        let folder = existing_folder(&dir, &rel_path).map_err(WriteFailure::none)?;
        let leaf = rel_path
            .file_name()
            .ok_or_else(|| WriteFailure::none(ChanError::PathEmpty))?;
        if content.is_empty() {
            (self.publish_step(rel))();
            // A name claimed through the folder's handle once the path names
            // another folder would land where nothing names it.
            let named = self.root_path_names(&dir).and_then(|root| {
                Ok(root && fs_ops::named_folder(&dir, &rel_path, &folder)?.is_some())
            });
            match named {
                Ok(true) => {}
                named => return self.settle(rel, named).map_err(WriteFailure::none),
            }
            let mut options = cap_std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            match folder.open_with(leaf, &options) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(WriteFailure::none(ChanError::PathAlreadyExists(
                        rel.to_string(),
                    )));
                }
                Err(error) => return Err(WriteFailure::unknown(map_cap_err(error, &rel_path))),
            }
            #[cfg(any(test, feature = "test-hooks"))]
            crate::workspace::empty_create_hooks::run(&self.root_path.join(rel));
            // The root can still move between the look and the claim.
            return self.ensure_root_available().map_err(WriteFailure::unknown);
        }
        let published = fs_ops::stream_and_publish_into(
            &dir,
            &folder,
            &rel_path,
            fs_ops::AtomicWriteDestination::Create,
            AtomicWriteKind::Text,
            semantic_write_budget(None),
            true,
            fs_ops::Publication::CreateNew,
            fs_ops::Durability::Folder,
            &self.publish_point(rel),
            |sink| sink.write_chunk(content.as_bytes()),
        );
        match published {
            Ok(()) => self.ensure_root_available().map_err(WriteFailure::unknown),
            Err(failure) => Err(WriteFailure {
                error: self.ensure_root_available().err().unwrap_or(failure.error),
                published: failure.published,
            }),
        }
    }

    /// Create a directory chain under the root. A chain that exists already,
    /// the leaf included, is not an error.
    pub(crate) fn create_dir(&self, rel: &str) -> Result<()> {
        let rel_path = self.rel(rel)?;
        self.dir()
            .create_dir_all(&rel_path)
            .map_err(ChanError::from)?;
        Ok(())
    }

    /// Create the directory `rel`, which must not exist yet, making the
    /// folders above it as needed. Any entry at `rel` (a file, a directory,
    /// a symlink), there before the call or made meanwhile, is kept and the
    /// answer is `PathAlreadyExists(rel)`: only the leaf is made by an
    /// exclusive `mkdir`. A folder on the way that cannot be made, a file
    /// in its place included, is reported as the error it is. The
    /// `judged_publish_hooks` hook of `rel` runs just before that `mkdir`,
    /// and then, as before a write's publication, the root path must still
    /// name the root handle the create resolved
    /// ([`root_path_names`](Self::root_path_names)): where it does not,
    /// the leaf is not made and the answer is a write's
    /// ([`settle`](Self::settle)), the root's loss, or the write conflict
    /// where the root is not lost. The folders above the leaf are made
    /// before that look.
    pub(crate) fn create_dir_new(&self, rel: &str) -> Result<()> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        // Resolving the leaf names an escaping parent symlink as such.
        match dir.symlink_metadata(&rel_path) {
            Ok(_) => return Err(ChanError::PathAlreadyExists(rel.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        #[cfg(test)]
        parents_window::open();
        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                dir.create_dir_all(parent)
                    .map_err(|error| map_cap_err(error, &rel_path))?;
            }
        }
        (self.publish_step(rel))();
        // The root handle reaches its tree however that tree was moved, so
        // a leaf made through it once the root path names another directory
        // would land outside the root.
        match self.root_path_names(&dir) {
            Ok(true) => {}
            named => return self.settle(rel, named),
        }
        match dir.create_dir(&rel_path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(ChanError::PathAlreadyExists(rel.to_string()))
            }
            Err(error) => Err(map_cap_err(error, &rel_path)),
        }
    }

    /// The folders above `rel` ([`MissingFolders`]), by a look through the
    /// root handle that makes nothing ([`missing_folders_in`]), after the
    /// root is checked.
    pub(crate) fn missing_folders(&self, rel: &str) -> Result<MissingFolders> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        missing_folders_in(&dir, &rel_path)
    }

    /// Make the folder `rel` in the folder above it, which must exist, by
    /// one exclusive `mkdir` through that folder's handle: nothing above it
    /// is made and no temporary is made in it. The folder above is opened
    /// first ([`existing_folder`]), a missing one being
    /// [`ChanError::NotFound`] with nothing made. Then, as before the leaf
    /// of [`create_dir_new`](Self::create_dir_new), the
    /// `judged_publish_hooks` hook of `rel` runs and the root path must
    /// still name the root handle the call resolved, and, as before a
    /// publication, the path must still name the folder that handle is
    /// ([`fs_ops::named_folder`]): where either does not, nothing is made
    /// anywhere and the answer is a write's ([`settle`](Self::settle)), the
    /// root's loss or the write conflict. What stays open is the step
    /// between those looks and the `mkdir`, as for a publication.
    /// The `mkdir`'s success alone makes [`MadeFolder::Made`], with the
    /// folder's identity read through the same handle right after it. A
    /// name the `mkdir` finds taken confers nothing: where
    /// [`judge_on_the_way`] judges it a folder (a directory, or a symlink
    /// inside the root to one) it is [`MadeFolder::AlreadyADirectory`], and
    /// any other entry, a symlink out of the root included, is
    /// [`ChanError::PathAlreadyExists`] naming `rel`, as `create_dir_new`
    /// answers a taken leaf. No folder is synced.
    pub(crate) fn make_folder(&self, rel: &str) -> Result<MadeFolder> {
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(rel)?;
        let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
        let parent = existing_folder(&dir, &rel_path)?;
        (self.publish_step(rel))();
        // The root handle reaches its tree however that tree was moved, and
        // the parent's handle its folder wherever that folder went, so a
        // folder made through them once the root path, or the path, names
        // another directory would land where nothing names it.
        let named = self
            .root_path_names(&dir)
            .and_then(|root| Ok(root && fs_ops::named_folder(&dir, &rel_path, &parent)?.is_some()));
        match named {
            Ok(true) => {}
            named => {
                return Err(self
                    .settle(rel, named)
                    .expect_err("settle answers an error for every root look but a named root"))
            }
        }
        match parent.create_dir(leaf) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return match judge_on_the_way(&dir, &rel_path, &rel_path)? {
                    OnTheWay::Folder => Ok(MadeFolder::AlreadyADirectory),
                    // What took the name, gone again by the look or not, a
                    // link out of the root included: a taken name, as
                    // `create_dir_new` answers a taken leaf.
                    OnTheWay::Other(_) | OnTheWay::Missing => {
                        Err(ChanError::PathAlreadyExists(rel.to_string()))
                    }
                };
            }
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        match crate::file_identity::dir_at(&parent, leaf) {
            Ok(Some(node)) => Ok(MadeFolder::Made(OwnedFolder {
                rel: fs_ops::rel_path_text(&rel_path),
                node,
            })),
            Ok(None) => Err(ChanError::Io(format!(
                "the folder made at {rel} was replaced before its identity was read"
            ))),
            Err(error) => Err(map_cap_err(error, &rel_path)),
        }
    }

    /// Remove `owned` only while its path names, in the folder above it,
    /// the very directory its `mkdir` made, and that directory is empty:
    /// the name's identity is compared with the token's through that
    /// folder's handle, then the name is removed through the same handle by
    /// one `rmdir`, which removes no directory that holds anything (the
    /// withdrawal of a published directory in `no_replace` does the same).
    /// Anything else is kept untouched and the answer says why
    /// ([`FolderKept`]), the root's check and every look or removal that
    /// fails included.
    pub(crate) fn remove_owned_folder(&self, owned: &OwnedFolder) -> FolderRemoval {
        match self.remove_owned_folder_checked(owned) {
            Ok(removal) => removal,
            Err(error) => FolderRemoval::Kept(FolderKept::Failed(error)),
        }
    }

    fn remove_owned_folder_checked(&self, owned: &OwnedFolder) -> Result<FolderRemoval> {
        use std::io::ErrorKind;
        let kept = |why| Ok(FolderRemoval::Kept(why));
        self.ensure_root_available()?;
        let (dir, rel_path) = self.resolve_io(&owned.rel)?;
        let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
        let parent = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            None => dir
                .try_clone()
                .map_err(|error| map_cap_err(error, &rel_path))?,
            Some(parent) => match dir.open_dir(parent) {
                Ok(parent) => parent,
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    return kept(FolderKept::Gone);
                }
                Err(error) => return Err(map_cap_err(error, &rel_path)),
            },
        };
        match crate::file_identity::dir_at(&parent, leaf) {
            Ok(Some(node)) if node == owned.node => {}
            Ok(_) => return kept(FolderKept::Replaced),
            Err(error) if error.kind() == ErrorKind::NotFound => return kept(FolderKept::Gone),
            Err(error) => return Err(map_cap_err(error, &rel_path)),
        }
        match parent.remove_dir(leaf) {
            Ok(()) => Ok(FolderRemoval::Removed),
            Err(error) if error.kind() == ErrorKind::NotFound => kept(FolderKept::Gone),
            // POSIX lets `rmdir` refuse a directory that holds an entry with
            // either `ENOTEMPTY` or `EEXIST`.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists
                ) =>
            {
                kept(FolderKept::NotEmpty)
            }
            Err(error) => Err(map_cap_err(error, &rel_path)),
        }
    }

    /// Validate a rename without mutation and report what the destination
    /// holds: nothing, or the source itself. Anything else there is refused
    /// with `PathAlreadyExists`.
    pub(crate) fn preflight_rename(&self, from: &str, to: &str) -> Result<RenameDestination> {
        self.ensure_root_available()?;
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        self.ensure_destination_outside_source(from, to)?;
        // Source must exist as a regular file or directory; refuse
        // to move a symlink or special file. (renaming a symlink
        // is well-defined at the syscall level but not something
        // the editor should ever do silently.)
        let src_meta = self
            .dir()
            .symlink_metadata(&from_rel)
            .map_err(ChanError::from)?;
        let src_ft = src_meta.file_type();
        if !(src_ft.is_dir() || (src_ft.is_file() && !src_ft.is_symlink())) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&src_ft).to_string(),
                path: self.root_path.join(&from_rel),
            });
        }
        let destination = match self.dir().symlink_metadata(&to_rel) {
            Ok(dst_meta) => {
                if dst_meta.file_type().is_symlink() {
                    return Err(ChanError::PathAlreadyExists(to.to_string()));
                }
                #[cfg(unix)]
                let same = {
                    use cap_std::fs::MetadataExt;
                    src_meta.dev() == dst_meta.dev() && src_meta.ino() == dst_meta.ino()
                };
                // Native canonical paths resolve Windows case aliases;
                // cap-std's manual canonicalization preserves input casing.
                #[cfg(not(unix))]
                let same = self.root_path.join(&from_rel).canonicalize()?
                    == self.root_path.join(&to_rel).canonicalize()?;
                if !same {
                    return Err(ChanError::PathAlreadyExists(to.to_string()));
                }
                RenameDestination::Source {
                    directory: src_ft.is_dir(),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => RenameDestination::Absent,
            Err(error) => return Err(map_cap_err(error, &to_rel)),
        };
        Ok(destination)
    }

    pub(crate) fn preflight_rename_checked(
        &self,
        from: &str,
        to: &str,
        expected: Option<RenameDestination>,
    ) -> Result<RenameDestination> {
        let destination = self.preflight_rename(from, to)?;
        if expected.is_some_and(|expected| expected != destination) {
            return Err(ChanError::WriteConflict {
                current_mtime_ns: None,
            });
        }
        Ok(destination)
    }

    /// Rename within the root through the capability handle. A destination
    /// the preflight found absent is committed with a rename that refuses an
    /// existing name, so one created after the check is kept and the rename
    /// is `PathAlreadyExists`: of two moves to one free name, one lands and
    /// the other keeps its source.
    pub(crate) fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.rename_checked(from, to, None).map(|_| ())
    }

    /// Return false for a verified no-op so a link rewrite cannot turn
    /// two names of one file into separate files.
    pub(crate) fn rename_checked(
        &self,
        from: &str,
        to: &str,
        expected: Option<RenameDestination>,
    ) -> Result<bool> {
        let destination = self.preflight_rename_checked(from, to, expected)?;
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        if from_rel == to_rel && matches!(destination, RenameDestination::Source { .. }) {
            return Ok(false);
        }
        // A directory renamed onto another spelling of itself needs no
        // write probe.
        if destination != (RenameDestination::Source { directory: true }) {
            self.ensure_writable(to)?;
        }
        if let Some(parent) = to_rel.parent() {
            if !parent.as_os_str().is_empty() {
                self.dir().create_dir_all(parent).map_err(ChanError::from)?;
            }
        }
        self.commit_rename(from, to, &from_rel, &to_rel, destination)
    }

    /// The looks of a rename planned to be issued later
    /// ([`rename_planned`](Self::rename_planned)), which change nothing and
    /// hold no handle when they return ([`RenameLook`]). In this order:
    /// [`preflight_rename_checked`](Self::preflight_rename_checked) with
    /// `expected`, its answers standing; then, unless the two paths are the
    /// same path or a folder is renamed onto another spelling of itself, the
    /// two cases in which [`rename_checked`](Self::rename_checked) runs no
    /// write preflight, the look that preflight takes at the destination's
    /// name ([`writable_name`](Self::writable_name)), a read-only file there
    /// refused as it refuses one; then the source, recorded as
    /// [`copy_source`](Self::copy_source) records one; then the folder that
    /// holds the destination's name, opened once as [`existing_folder`]
    /// opens it, a missing one being `NotFound` naming it with nothing made,
    /// and, where the name's look ran, refused where it is read-only as the
    /// write preflight refuses it ([`refuse_read_only_folder`]); its identity
    /// is recorded and the handle dropped. What the write preflight makes,
    /// the missing folders and a probe temporary in the last one, is never
    /// made.
    pub(crate) fn plan_rename(
        &self,
        from: &str,
        to: &str,
        expected: Option<RenameDestination>,
    ) -> Result<RenameLook> {
        let destination = self.preflight_rename_checked(from, to, expected)?;
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        let same_path =
            from_rel == to_rel && matches!(destination, RenameDestination::Source { .. });
        let looks = !same_path && destination != (RenameDestination::Source { directory: true });
        if looks {
            self.writable_name(to)?;
        }
        let source = self.copy_source(from)?.entry;
        let folder = {
            let folder = existing_folder(&self.dir(), &to_rel)?;
            if looks {
                refuse_read_only_folder(&folder, &to_rel)?;
            }
            crate::file_identity::dir_node(&folder).map_err(|error| map_cap_err(error, &to_rel))?
        };
        Ok(RenameLook {
            from: from.to_string(),
            to: to.to_string(),
            destination,
            same_path,
            source,
            folder,
        })
    }

    /// Issue the rename `look` planned ([`plan_rename`](Self::plan_rename)),
    /// answering as [`rename_checked`](Self::rename_checked) answers: true
    /// when the entry was renamed, false for a verified no-op. In this
    /// order: [`preflight_rename_checked`](Self::preflight_rename_checked)
    /// requiring the class the plan found, its answers standing; the same
    /// path is false; the source, looked at once in its opened folder, must
    /// still be what the plan recorded (a file the same and unwritten, a
    /// folder the same), else the write conflict with no time
    /// ([`copy_changed`]); the folder that holds the destination's name,
    /// opened as the plan opened it, must be the folder the plan recorded, a
    /// missing one being `NotFound` naming it and another one the same write
    /// conflict; then the commit `rename_checked` ends in. The write
    /// preflight is not run, so no folder and no probe is made: what the
    /// plan looked at (a read-only folder, a read-only file at a name that is
    /// the source's) is not looked at again, so a mode changed since the plan
    /// leaves the system's answer to the rename to stand. Neither look's
    /// handle is held across the commit.
    pub(crate) fn rename_planned(&self, look: &RenameLook) -> Result<bool> {
        let Some((from, to)) = self.recheck_rename(look)? else {
            return Ok(false);
        };
        self.commit_rename(&look.from, &look.to, &from, &to, look.destination)
    }

    pub(crate) fn recheck_rename(
        &self,
        look: &RenameLook,
    ) -> Result<Option<(std::path::PathBuf, std::path::PathBuf)>> {
        let destination =
            self.preflight_rename_checked(&look.from, &look.to, Some(look.destination))?;
        let from_rel = self.rel(&look.from)?;
        let to_rel = self.rel(&look.to)?;
        if from_rel == to_rel && matches!(destination, RenameDestination::Source { .. }) {
            return Ok(None);
        }
        if !self.source_is(&from_rel, look.source)? {
            return Err(copy_changed());
        }
        let folder = {
            let folder = existing_folder(&self.dir(), &to_rel)?;
            crate::file_identity::dir_node(&folder).map_err(|error| map_cap_err(error, &to_rel))?
        };
        if folder != look.folder {
            return Err(copy_changed());
        }
        Ok(Some((from_rel, to_rel)))
    }

    /// Whether the name `from_rel` holds the entry `recorded`, by one look
    /// in its opened folder that follows no final link: a file the same and
    /// unwritten, a folder the same. A name that holds nothing or another
    /// kind of entry does not.
    fn source_is(&self, from_rel: &std::path::Path, recorded: SourceEntry) -> Result<bool> {
        use crate::file_identity::{dir_at, file_at};

        let (parent, leaf) = parent_of(&self.dir(), from_rel)?;
        match recorded {
            SourceEntry::File(file) => present(file_at(&parent, leaf)).map(|now| {
                now.flatten()
                    .is_some_and(|now| file.same_file_unwritten(&now))
            }),
            SourceEntry::Folder(node) => {
                present(dir_at(&parent, leaf)).map(|now| now.flatten() == Some(node))
            }
        }
        .map_err(|error| map_cap_err(error, from_rel))
    }

    /// The look a removal of `rel_path` plans from ([`RemovalLook`]), and the
    /// folder that holds the source's name, opened as
    /// [`removal_parent`](Self::removal_parent) opens it. The name is looked
    /// at in that folder without following it: nothing there is `NotFound`
    /// (`not found: <path>`), a symlink or a special file `SpecialFile`, and
    /// another kind of entry taking the name between the look and the read of
    /// its identity the write conflict with no time. The source is recorded
    /// as [`copy_source`](Self::copy_source) records one, the folder by its
    /// identity. Nothing is made.
    pub(crate) fn look_removal(
        &self,
        rel_path: &std::path::Path,
    ) -> Result<(RemovalLook, cap_std::fs::Dir)> {
        use crate::file_identity::{dir_at, dir_node, file_at};

        let (parent, leaf) = self.removal_parent(rel_path)?;
        let meta = match parent.symlink_metadata(leaf) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ChanError::NotFound(format!(
                    "not found: {}",
                    fs_ops::rel_path_text(rel_path)
                )));
            }
            Err(error) => return Err(map_cap_err(error, rel_path)),
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() || !(file_type.is_dir() || file_type.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&file_type).to_string(),
                path: self.root_path.join(rel_path),
            });
        }
        let source = if file_type.is_file() {
            file_at(&parent, leaf).map(|file| file.map(SourceEntry::File))
        } else {
            dir_at(&parent, leaf).map(|node| node.map(SourceEntry::Folder))
        }
        .map_err(|error| map_cap_err(error, rel_path))?
        .ok_or_else(copy_changed)?;
        let folder = dir_node(&parent).map_err(|error| map_cap_err(error, rel_path))?;
        Ok((
            RemovalLook {
                source,
                parent: folder,
            },
            parent,
        ))
    }

    /// The folder that holds the last name of `rel_path`, opened as
    /// [`existing_folder`] opens a path's folder (the root for a top-level
    /// name, a symlink inside the root to a directory followed, a folder
    /// missing on the way `NotFound` naming it, nothing made), and that name.
    pub(crate) fn removal_parent<'a>(
        &self,
        rel_path: &'a std::path::Path,
    ) -> Result<(cap_std::fs::Dir, &'a std::ffi::OsStr)> {
        let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
        Ok((existing_folder(&self.dir(), rel_path)?, leaf))
    }

    /// The commit of a checked rename once its checks are done, which
    /// [`rename_checked`](Self::rename_checked) and
    /// [`rename_planned`](Self::rename_planned) share. A destination found
    /// absent is taken by a rename that refuses an existing name
    /// ([`move_entry`](Self::move_entry)). A destination that is the source
    /// itself is, on Unix, left alone, false, unless its spelling differs
    /// only in case and the folder does not store it
    /// ([`changes_stored_case`](Self::changes_stored_case)); that spelling,
    /// and every one off Unix, is taken by a plain rename.
    fn commit_rename(
        &self,
        from: &str,
        to: &str,
        from_rel: &std::path::Path,
        to_rel: &std::path::Path,
        destination: RenameDestination,
    ) -> Result<bool> {
        #[cfg(test)]
        rename_window::open();
        match destination {
            RenameDestination::Absent => self
                .move_entry(from_rel, to_rel)
                .map_err(|refused| refused.into_error(to)),
            RenameDestination::Source { .. } => {
                #[cfg(unix)]
                {
                    // A rename between hard links has no effect while both
                    // names still denote the same inode. Issuing it could
                    // replace an intervening file and vacate the source.
                    let case_change = self.changes_stored_case(from_rel, to_rel)?;
                    self.preflight_rename_checked(from, to, Some(destination))?;
                    if !case_change {
                        return Ok(false);
                    }
                }
                #[cfg(not(unix))]
                let _ = from;
                self.dir()
                    .rename(from_rel, &self.dir(), to_rel)
                    .map_err(ChanError::from)
            }
        }?;
        Ok(true)
    }

    /// Two hard links can differ only in case on a case-sensitive mount.
    /// Only a spelling that resolves but has no entry of its own needs a
    /// rename. A directory or a singly linked file has just one spelling.
    #[cfg(unix)]
    fn changes_stored_case(&self, from: &std::path::Path, to: &std::path::Path) -> Result<bool> {
        use cap_std::fs::MetadataExt as _;

        if from.file_name() == to.file_name()
            || fs_ops::rel_path_text(from).to_uppercase()
                != fs_ops::rel_path_text(to).to_uppercase()
        {
            return Ok(false);
        }
        let dir = self.dir();
        let source = dir
            .symlink_metadata(from)
            .map_err(|error| map_cap_err(error, from))?;
        if source.is_dir() || source.nlink() == 1 {
            return Ok(true);
        }
        if from.parent() != to.parent() {
            use crate::file_identity::NodeId;
            let old = dir.metadata(from.parent().ok_or(ChanError::PathEmpty)?)?;
            let new = dir.metadata(to.parent().ok_or(ChanError::PathEmpty)?)?;
            if NodeId::from_metadata(&old) != NodeId::from_metadata(&new) {
                return Ok(false);
            }
        }
        let leaf = to.file_name().ok_or(ChanError::PathEmpty)?;
        let parent = to
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        for entry in dir
            .read_dir(parent)
            .map_err(|error| map_cap_err(error, parent))?
        {
            if entry?.file_name() == leaf {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the rename `look` planned changes only how its entry's name
    /// is stored: the rule the commit of a rename applies to a destination
    /// that is the source itself ([`commit_rename`](Self::commit_rename)).
    /// A destination that names nothing, and the same path, are no such
    /// change. On Unix it is one where the two leaves differ, the two paths
    /// are equal without case, and the source is a directory, a file with
    /// one name, or a file whose new spelling has no entry of its own
    /// ([`changes_stored_case`](Self::changes_stored_case)): a hard link to
    /// the source, and a parent spelled in another case with the leaf
    /// unchanged, are not. Off Unix it is one where the two leaves differ.
    /// The Unix rule looks at the source and lists the destination's
    /// folder; nothing is changed.
    pub(crate) fn is_case_change(&self, look: &RenameLook) -> Result<bool> {
        if look.same_path {
            return Ok(false);
        }
        let from = self.rel(&look.from)?;
        let to = self.rel(&look.to)?;
        #[cfg(any(test, feature = "test-hooks"))]
        if from.parent() == to.parent()
            && crate::move_hooks::fed_case_only(self.root(), &fs_ops::rel_path_text(&from))
        {
            return Ok(true);
        }
        if !matches!(look.destination, RenameDestination::Source { .. }) {
            return Ok(false);
        }
        #[cfg(unix)]
        {
            self.changes_stored_case(&from, &to)
        }
        #[cfg(not(unix))]
        {
            Ok(from.file_name() != to.file_name())
        }
    }

    /// Duplicate a regular file or subtree; the destination must not exist.
    /// Both arms build the copy in a stage beside the destination and publish
    /// it with a rename that refuses an existing name, so a destination taken
    /// while the copy ran is kept and the copy is `PathAlreadyExists`: of two
    /// copies to one free name, one lands and the other is refused.
    pub(crate) fn copy(&self, from: &str, to: &str) -> Result<CopyOutcome> {
        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        self.ensure_destination_outside_source(from, to)?;
        let src_meta = self
            .dir()
            .symlink_metadata(&from_rel)
            .map_err(ChanError::from)?;
        let src_ft = src_meta.file_type();
        if src_ft.is_symlink() || !(src_ft.is_dir() || src_ft.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&src_ft).to_string(),
                path: self.root_path.join(&from_rel),
            });
        }
        // Refuse to clobber before any stage exists. The server picks a free
        // name for a paste, so a destination that exists here was taken by
        // another writer: a conflict, answered like any other already-exists
        // refusal. The publishing rename refuses one that appears later.
        self.ensure_copy_destination_absent(to, &to_rel)?;
        let to_canon = canonical_posix(to);
        let mut created = Vec::new();
        if src_ft.is_file() {
            self.copy_file_exclusive(&from_rel, &to_rel, to, &to_canon)?;
            created.push(to_canon);
        } else {
            self.preflight_tree(&fs_ops::rel_path_text(&from_rel), true)?;
            let stage = self.create_copy_stage(&to_rel, &to_canon)?;
            if let Err(error) = self
                .copy_subtree(&from_rel, stage.rel(), &to_canon, &mut created)
                .and_then(|()| self.publish_copy(stage.rel(), &to_rel, to))
            {
                return Err(stage.discard(error));
            }
            stage.published();
        }
        created.sort();
        Ok(CopyOutcome { created })
    }

    /// Copy one regular file to `to_rel`, publishing it only while the name is
    /// still free: a destination taken meanwhile is kept and the copy is
    /// `PathAlreadyExists` for `to`. The file is staged under the
    /// destination's own name inside a stage directory, because the atomic
    /// writer keys the editable-text UTF-8 check on the path it writes and a
    /// dotted sibling name would classify by its last extension and skip it.
    /// `to_canon` is the final path a non-UTF-8 refusal names.
    pub(crate) fn copy_file_exclusive(
        &self,
        from_rel: &std::path::Path,
        to_rel: &std::path::Path,
        to: &str,
        to_canon: &str,
    ) -> Result<()> {
        let leaf = to_rel.file_name().ok_or(ChanError::PathEmpty)?;
        let stage = self.create_copy_stage(to_rel, to_canon)?;
        let staged = stage.rel().join(leaf);
        if let Err(error) = self
            .copy_one_file(from_rel, &staged, to_canon)
            .and_then(|()| self.publish_copy(&staged, to_rel, to))
        {
            return Err(stage.discard(error));
        }
        // The file has left its stage; dropping the guard removes the
        // emptied directory, best effort. A failure there is only logged
        // and the copy still succeeds: the file has already landed at
        // `to`, and an error now would report a finished copy as failed.
        drop(stage);
        // The atomic writer synced the stage directory and checked the
        // root before this rename committed; do both for the directory
        // that holds the destination name.
        let dir = self.dir();
        match to_rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => fs_ops::sync_dir_handle(
                &dir.open_dir(parent)
                    .map_err(|error| map_cap_err(error, to_rel))?,
            )?,
            None => fs_ops::sync_dir_handle(&dir)?,
        }
        self.ensure_root_available()
    }

    /// Reserve a fresh stage directory beside `to_rel` for a copy in flight,
    /// creating the destination's parents first, and return the guard that
    /// removes it unless it is published. Beside it, so the publishing
    /// rename never crosses filesystems; after a root check, so nothing is
    /// created inside a root that was renamed or unlinked away. The
    /// stage lives in the watched tree even when the copy is refused, so
    /// its create and remove events can reach the watcher.
    pub(crate) fn create_copy_stage(
        &self,
        to_rel: &std::path::Path,
        to_canon: &str,
    ) -> Result<CopyStage<'_>> {
        self.ensure_root_available()?;
        let name = self.temp_sibling_name(to_canon)?;
        let rel = self.rel(&name)?;
        if let Some(parent) = to_rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.dir().create_dir_all(parent)?;
        }
        self.dir().create_dir(&rel)?;
        Ok(CopyStage {
            fs: self,
            name,
            rel,
            armed: true,
        })
    }

    /// Publish a finished copy, the file or directory staged at `staged`
    /// inside a stage this copy made, at `to_rel` without replacing anything
    /// ([`crate::no_replace::publish`]): a name taken after the absence check
    /// is kept and the copy is `PathAlreadyExists` for `to`, or for the child
    /// of `to` a directory install found taken. A file the publication
    /// created and copied into, which another writer replaced, wrote or
    /// removed before the copy was proved, is left as that writer left it,
    /// and the copy is [`ChanError::WriteConflict`] naming the modification
    /// time of what has the name `to` now, if anything does: bytes were
    /// exposed there, so it is not a taken name.
    pub(crate) fn publish_copy(
        &self,
        staged: &std::path::Path,
        to_rel: &std::path::Path,
        to: &str,
    ) -> Result<()> {
        use crate::no_replace::{publish, PrivateStage};

        #[cfg(test)]
        copy_window::open();
        let published = publish(&self.dir(), PrivateStage::claimed(staged), to_rel);
        self.copy_publication_answer(published, std::path::Path::new(""), to)
    }

    /// What a copy answers for its publication `published`
    /// ([`publish_copy`](Self::publish_copy)), the destination `to` given
    /// relative to the folder `base` names (`""` for the root): a taken name
    /// is `PathAlreadyExists` for `to`, or for the child of `to` a directory
    /// install found taken, and a file the publication created and lost
    /// before it was proved is the write conflict naming the modification
    /// time of what has the name `to` now, if anything does.
    fn copy_publication_answer(
        &self,
        published: std::io::Result<()>,
        base: &std::path::Path,
        to: &str,
    ) -> Result<()> {
        use crate::no_replace::{taken_child, was_lost_after_create};

        match published {
            Ok(()) => Ok(()),
            Err(error) if was_lost_after_create(&error) => Err(ChanError::WriteConflict {
                current_mtime_ns: self.stat(to).ok().and_then(|stat| stat.mtime_ns),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(ChanError::PathAlreadyExists(match taken_child(&error) {
                    Some(child) => fs_ops::rel_path_text(&base.join(child)),
                    None => to.to_string(),
                }))
            }
            Err(error) => Err(ChanError::from(error)),
        }
    }

    /// Refuse directory destinations whose physical ancestry contains the
    /// source. Run before creating parents or a copy stage. External path
    /// replacements between this check and the mutation remain a race.
    pub(crate) fn ensure_destination_outside_source(&self, from: &str, to: &str) -> Result<()> {
        use std::path::Path;

        let from_rel = self.rel(from)?;
        let to_rel = self.rel(to)?;
        let from_text = fs_ops::rel_path_text(&from_rel);
        let to_text = fs_ops::rel_path_text(&to_rel);
        if descends_into(&from_text, &to_text) {
            return Err(ChanError::DestinationInsideSource(to_text));
        }
        let dir = self.dir();
        let source = dir.symlink_metadata(&from_rel).map_err(ChanError::from)?;
        if !source.is_dir() {
            return Ok(());
        }
        let mut ancestor = to_rel.parent().unwrap_or(Path::new(""));
        let canonical = loop {
            let path = if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            };
            match dir.canonicalize(path) {
                Ok(path) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let Some(parent) = ancestor.parent() else {
                        return Err(map_cap_err(error, ancestor));
                    };
                    ancestor = parent;
                }
                Err(error) => return Err(map_cap_err(error, ancestor)),
            }
        };
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            // Canonical paths are sandboxed and root-relative. Checking every
            // physical prefix also catches aliases to descendants of source.
            for ancestor in canonical.ancestors() {
                let metadata = if ancestor.as_os_str().is_empty() {
                    dir.dir_metadata()
                } else {
                    dir.metadata(ancestor)
                }
                .map_err(|error| map_cap_err(error, ancestor))?;
                if source.dev() == metadata.dev() && source.ino() == metadata.ino() {
                    return Err(ChanError::DestinationInsideSource(to_text));
                }
            }
        }
        #[cfg(not(unix))]
        {
            // Native canonicalization normalizes case; cap-std preserves the
            // input casing. The capability check above validates the sandbox.
            let source = self.root_path.join(&from_rel).canonicalize()?;
            let destination = self.root_path.join(canonical).canonicalize()?;
            if destination.starts_with(source) {
                return Err(ChanError::DestinationInsideSource(to_text));
            }
        }
        Ok(())
    }

    fn ensure_copy_destination_absent(&self, to: &str, rel: &std::path::Path) -> Result<()> {
        match self.dir().symlink_metadata(rel) {
            Ok(_) => Err(ChanError::PathAlreadyExists(to.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(map_cap_err(error, rel)),
        }
    }

    /// Verify each copy source under `rel` is a readable regular file or directory before any mutation starts, so a failure cannot strand a half-copied destination. Reserved write temporaries are not sources.
    pub(crate) fn preflight_tree(&self, rel: &str, skip_control_dirs: bool) -> Result<()> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        let ft = meta.file_type();
        if ft.is_symlink() || !(ft.is_file() || ft.is_dir()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&ft).to_string(),
                path: rel_path,
            });
        }
        if ft.is_file() {
            dir.open(&rel_path)
                .map_err(|e| ChanError::io_with_context(e, format!("unreadable source {rel}")))?;
            return Ok(());
        }
        for entry in dir.read_dir(&rel_path).map_err(|e| {
            ChanError::io_with_context(e, format!("unreadable source directory {rel}"))
        })? {
            let entry = entry.map_err(ChanError::from)?;
            let name = entry.file_name();
            if fs_ops::is_atomic_write_temp_name(&name.to_string_lossy()) {
                continue;
            }
            let Some(name) = name.to_str().map(str::to_owned) else {
                return Err(ChanError::Io(format!(
                    "source tree under {rel} contains a non-UTF-8 name"
                )));
            };
            if skip_control_dirs && matches!(name.as_str(), ".chan" | ".git" | ".hg") {
                continue;
            }
            self.preflight_tree(&format!("{rel}/{name}"), skip_control_dirs)?;
        }
        Ok(())
    }

    /// Remove the tree at `rel` (regular files and directories only; the
    /// preflight already refused everything else).
    pub(crate) fn remove_tree(&self, rel: &str) -> Result<()> {
        let (dir, rel_path) = self.resolve_io(rel)?;
        let meta = dir.symlink_metadata(&rel_path).map_err(ChanError::from)?;
        if meta.is_dir() {
            dir.remove_dir_all(&rel_path).map_err(ChanError::from)
        } else {
            dir.remove_file(&rel_path).map_err(ChanError::from)
        }
    }

    pub(crate) fn remove_tree_best_effort(&self, rel: &str) {
        if let Err(error) = self.remove_tree(rel) {
            tracing::warn!(rel, %error, "cleaning up temporary copy tree failed");
        }
    }

    /// A uniquely named sibling of `to` for the in-flight tree: same
    /// parent (so the final rename never crosses filesystems), dot-hidden,
    /// suffixed from a clock-plus-counter source and existence-checked so
    /// collisions are unlikely. Directory callers reserve it with create_dir.
    pub(crate) fn temp_sibling_name(&self, to: &str) -> Result<String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let (parent, leaf) = match to.rsplit_once('/') {
            Some((parent, leaf)) => (parent, leaf),
            None => ("", to),
        };
        for _ in 0..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let name = format!(".{leaf}.chan-copy-{nanos:08x}{seq:04x}");
            let candidate = if parent.is_empty() {
                name
            } else {
                format!("{parent}/{name}")
            };
            let (dir, candidate_path) = self.resolve_io(&candidate)?;
            if dir.symlink_metadata(&candidate_path).is_err() {
                return Ok(candidate);
            }
        }
        Err(ChanError::Io(format!(
            "could not allocate a temporary sibling for {to}"
        )))
    }

    /// Copy one regular file from `from` to `to` (both root-relative)
    /// through the bounded reader and the bytes-mode atomic sink. The sink
    /// supplies the real binary budget, incremental UTF-8 validation for
    /// editable destinations, same-directory atomic commit, and temp cleanup
    /// for every source-read or sink failure; a source larger than the
    /// budget is refused before any chunk is written.
    pub(crate) fn copy_file_stream(&self, from: &str, to: &str) -> Result<()> {
        let mut reader = self.read_bytes_bounded(from)?;
        self.write_atomic_stream(to, AtomicWriteKind::Bytes, |sink| {
            feed_copied_bytes(&mut reader, sink, &mut |_| Ok(()))
        })?;
        Ok(())
    }

    /// Copy one regular file from `src_rel` to `dst_rel` (both relative
    /// to `self.dir()`). `dst_canon` is the file's final workspace-rooted
    /// POSIX path: `dst_rel` is inside a copy stage, so the final path is what
    /// a non-UTF-8 refusal names.
    fn copy_one_file(
        &self,
        src_rel: &std::path::Path,
        dst_rel: &std::path::Path,
        dst_canon: &str,
    ) -> Result<()> {
        let src_str = src_rel
            .to_str()
            .ok_or_else(|| ChanError::Io("source contains a non-UTF-8 name".into()))?;
        let dst_str = dst_rel
            .to_str()
            .ok_or_else(|| ChanError::Io("destination contains a non-UTF-8 name".into()))?;
        self.copy_file_stream(src_str, dst_str)
            .map_err(|error| match error {
                ChanError::NonUtf8EditableText(_) => non_utf8_editable_text(dst_canon),
                error => error,
            })
    }

    /// Recursively copy the contents of directory `src_rel` into the already-created `dst_rel`. Skips control dirs and reserved write temporaries; refuses special files; recreates child directories before copying their files.
    fn copy_subtree(
        &self,
        src_rel: &std::path::Path,
        dst_rel: &std::path::Path,
        dst_canon: &str,
        created: &mut Vec<String>,
    ) -> Result<()> {
        let read = self.dir().read_dir(src_rel).map_err(ChanError::from)?;
        for entry in read {
            let entry = entry.map_err(ChanError::from)?;
            let Some((name, is_dir)) = self.copied_entry(src_rel, &entry)? else {
                continue;
            };
            let child_src = src_rel.join(&name);
            let child_dst = dst_rel.join(&name);
            let child_dst_canon = format!("{dst_canon}/{name}");
            if is_dir {
                self.dir()
                    .create_dir_all(&child_dst)
                    .map_err(ChanError::from)?;
                self.copy_subtree(&child_src, &child_dst, &child_dst_canon, created)?;
            } else {
                self.copy_one_file(&child_src, &child_dst, &child_dst_canon)?;
                created.push(child_dst_canon);
            }
        }
        Ok(())
    }

    /// The entry `entry` of the source folder `src_rel` as a copy takes it:
    /// `None` where the copy leaves it out ([`skipped_by_copy`]), else its
    /// name and whether it is a folder. A name that is not UTF-8, and an
    /// entry that is neither a regular file nor a folder, are refused.
    fn copied_entry(
        &self,
        src_rel: &std::path::Path,
        entry: &cap_std::fs::DirEntry,
    ) -> Result<Option<(String, bool)>> {
        let name = entry.file_name();
        if skipped_by_copy(&name) {
            return Ok(None);
        }
        let name_str = name.to_str().ok_or_else(|| {
            ChanError::Io(format!(
                "source tree under {} contains a non-UTF-8 name",
                src_rel.display()
            ))
        })?;
        let ft = entry.file_type().map_err(ChanError::from)?;
        if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&ft).to_string(),
                path: self.root_path.join(src_rel.join(&name)),
            });
        }
        Ok(Some((name_str.to_owned(), ft.is_dir())))
    }

    /// What a staged copy of `from` will read ([`CopySource`]), by a look
    /// that reads no byte and follows no final link: a regular file with its
    /// identity and the marks a write moves, or a folder by its identity. A
    /// symlink or a special file is refused as [`copy`](Self::copy) refuses
    /// it, and a missing source is `NotFound`.
    pub(crate) fn copy_source(&self, from: &str) -> Result<CopySource> {
        use crate::file_identity::{dir_at, file_at};

        let from_rel = self.rel(from)?;
        let dir = self.dir();
        let meta = dir.symlink_metadata(&from_rel).map_err(ChanError::from)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() || !(file_type.is_dir() || file_type.is_file()) {
            return Err(ChanError::SpecialFile {
                kind: describe_cap_file_kind(&file_type).to_string(),
                path: self.root_path.join(&from_rel),
            });
        }
        let (parent, leaf) = parent_of(&dir, &from_rel)?;
        let entry = if file_type.is_file() {
            file_at(&parent, leaf).map(|file| file.map(SourceEntry::File))
        } else {
            dir_at(&parent, leaf).map(|node| node.map(SourceEntry::Folder))
        }
        .map_err(|error| map_cap_err(error, &from_rel))?;
        // Another kind of entry took the name between the two looks.
        let entry = entry.ok_or_else(copy_changed)?;
        Ok(CopySource {
            path: fs_ops::rel_path_text(&from_rel),
            entry,
        })
    }

    /// The folder `dir` names, `""` for the root, opened once to stage
    /// copies into ([`CopyFolder`]): the root is checked, and the folder is
    /// resolved as [`existing_folder`] resolves a destination's folder, a
    /// symlink inside the root to a directory followed. A folder missing on
    /// the way, the folder itself included, is `NotFound` naming it
    /// (`not found: <folder>`), with nothing made; anything else on the way
    /// that is not a folder answers what [`missing_folders_of`] answers for
    /// it.
    pub(crate) fn copy_folder(&self, dir: &str) -> Result<CopyFolder> {
        self.ensure_root_available()?;
        let root = self.dir();
        let (handle, rel) = match self.rel(dir) {
            Ok(folder) => (
                open_folder_on_the_way(&root, &folder, &folder)?,
                fs_ops::rel_path_text(&folder),
            ),
            Err(ChanError::PathEmpty) => (
                root.try_clone()
                    .map_err(|error| map_cap_err(error, std::path::Path::new("")))?,
                String::new(),
            ),
            Err(error) => return Err(error),
        };
        Ok(CopyFolder {
            dir: Arc::new(handle),
            rel,
        })
    }

    /// Copy what `source` recorded to `to` in a stage of its own, made in
    /// `folder`, which must be the folder that holds `to`'s name, and seal
    /// it, publishing nothing ([`StagedCopy`]). A `to` whose name another
    /// folder holds is [`ChanError::PathEscape`] before anything is read or
    /// made. The checks then come in [`copy`](Self::copy)'s order: a
    /// destination inside the source is refused; the source must still be
    /// what `source` recorded (a file the same and unwritten, by the handle
    /// its bytes are read through; a folder the same, by the handle its
    /// walk lists), else the copy changed ([`copy_changed`]); `to` must be
    /// free; a folder's tree is preflighted
    /// ([`preflight_tree`](Self::preflight_tree)). The root is checked, and
    /// the stage is made through `folder`'s handle, which no stage copy opens
    /// again, by one exclusive `mkdir` under the hidden name
    /// [`temp_sibling_name`](Self::temp_sibling_name) gives; the staged copy
    /// keeps a clone of that handle. Nothing else is made outside the stage.
    ///
    /// Each file goes through the bounded reader into an atomic temporary
    /// in its stage folder under the budget and UTF-8 policy of `copy`, the
    /// final path naming it in a refusal. `cancelled` is asked before each
    /// file and with each chunk; a yes ends the copy as
    /// [`ChanError::Cancelled`]. Each source file's identity and marks are
    /// read from its open handle before its first byte and again once its
    /// read ends, however it ends, and a difference is the copy changed (a
    /// write that shortened the file included). Each staged file is read
    /// back whole through a handle of its own and compared with the SHA-256
    /// taken as it streamed: another is an `Io` error naming the file.
    /// Every folder of the stage is synced once what it holds is made, an
    /// empty one too. The seal is two manifests: the stage as
    /// [`crate::no_replace::scan`] reads it, and the source as it was read.
    /// A failure removes the stage before it answers, a removal that fails
    /// folded into the error.
    pub(crate) fn stage_copy(
        &self,
        source: &CopySource,
        folder: &CopyFolder,
        to: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<StagedCopy> {
        let from_rel = self.rel(&source.path)?;
        let to_rel = self.rel(to)?;
        if !folder.holds(&to_rel) {
            return Err(ChanError::PathEscape);
        }
        self.ensure_destination_outside_source(&source.path, to)?;
        let opened = self.open_recorded_source(source, &from_rel)?;
        self.ensure_copy_destination_absent(to, &to_rel)?;
        if matches!(opened, OpenedSource::Folder { .. }) {
            self.preflight_tree(&source.path, true)?;
        }
        self.ensure_root_available()?;
        let to_canon = canonical_posix(to);
        let to_leaf = to_rel
            .file_name()
            .ok_or(ChanError::PathEmpty)?
            .to_os_string();
        let stage_name = self.temp_sibling_name(&to_canon)?;
        let stage_leaf = std::path::Path::new(&stage_name)
            .file_name()
            .ok_or(ChanError::PathEmpty)?
            .to_os_string();
        folder
            .dir
            .create_dir(&stage_leaf)
            .map_err(|error| map_cap_err(error, std::path::Path::new(&stage_name)))?;
        let stage = HeldStage {
            folder: Arc::clone(&folder.dir),
            leaf: stage_leaf,
            name: stage_name,
            armed: true,
        };
        let file = matches!(opened, OpenedSource::File(_));
        let filled = self
            .fill_stage(&stage, opened, &from_rel, &to_canon, cancelled)
            .and_then(|(read, created)| {
                let sealed = crate::no_replace::scan(&stage.folder, &stage.leaf)
                    .map_err(|error| map_cap_err(error, std::path::Path::new(&stage.name)))?;
                Ok((read, created, sealed))
            });
        match filled {
            Ok((read, created, sealed)) => Ok(StagedCopy {
                stage,
                to: to_canon,
                to_leaf,
                file,
                sealed,
                source_path: source.path.clone(),
                source: read,
                created,
            }),
            Err(error) => Err(stage.discard(error)),
        }
    }

    /// Open the source `source` recorded as a staged copy reads it, only
    /// while it is still what was recorded: a file, through the bounded
    /// reader, whose handle is the recorded file, unwritten; a folder,
    /// opened from its parent without following a link, whose handle is the
    /// recorded folder. Anything else at the name, nothing included, is the
    /// copy changed.
    fn open_recorded_source(
        &self,
        source: &CopySource,
        from_rel: &std::path::Path,
    ) -> Result<OpenedSource> {
        match source.entry {
            SourceEntry::File(recorded) => {
                let file = self.open_copied_file(&source.path)?;
                if !recorded.same_file_unwritten(&file.before) {
                    return Err(copy_changed());
                }
                Ok(OpenedSource::File(file))
            }
            SourceEntry::Folder(node) => {
                let dir = self.dir();
                let (parent, leaf) = parent_of(&dir, from_rel).map_err(changed_if_gone)?;
                match crate::file_identity::open_dir_at(&parent, leaf, node)
                    .map_err(|error| map_cap_err(error, from_rel))?
                {
                    Some(dir) => Ok(OpenedSource::Folder { dir, node }),
                    None => Err(copy_changed()),
                }
            }
        }
    }

    /// Open the source file `path` through the bounded reader, as a copy
    /// reads it, and read the identity and marks of its handle before any
    /// byte is: a file gone, or no longer a regular file, is the copy
    /// changed.
    fn open_copied_file(&self, path: &str) -> Result<CopiedFile> {
        let reader = self.read_bytes_bounded(path).map_err(changed_if_gone)?;
        let held = reader
            .file
            .as_ref()
            .ok_or_else(|| ChanError::Io(format!("the bounded read of {path} holds no file")))?
            .try_clone()
            .map_err(ChanError::from)?
            .into_std();
        let before = crate::file_identity::file_of_handle(&held)
            .map_err(ChanError::from)?
            .ok_or_else(copy_changed)?;
        Ok(CopiedFile {
            path: path.to_owned(),
            reader,
            held,
            before,
        })
    }

    /// Copy the opened source into `stage`, sync every folder of the stage
    /// once what it holds is made, and answer the source as it was read and
    /// the final paths of the files the copy makes, sorted.
    fn fill_stage(
        &self,
        stage: &HeldStage,
        opened: OpenedSource,
        from_rel: &std::path::Path,
        to_canon: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(SourceManifest, Vec<String>)> {
        let top = stage
            .folder
            .open_dir(&stage.leaf)
            .map_err(|error| map_cap_err(error, std::path::Path::new(&stage.name)))?;
        let mut read = SourceManifest::default();
        let mut created = Vec::new();
        match opened {
            OpenedSource::File(file) => {
                if cancelled() {
                    return Err(ChanError::Cancelled);
                }
                let id = self.stage_file(file, &top, to_canon, cancelled)?;
                read.0
                    .insert(std::path::PathBuf::new(), SourceEntry::File(id));
                created.push(to_canon.to_string());
            }
            OpenedSource::Folder { dir, node } => {
                read.0
                    .insert(std::path::PathBuf::new(), SourceEntry::Folder(node));
                let mut walk = StageWalk {
                    read: &mut read,
                    created: &mut created,
                    cancelled,
                };
                self.stage_tree(
                    &dir,
                    from_rel,
                    std::path::Path::new(""),
                    &top,
                    to_canon,
                    &mut walk,
                )?;
            }
        }
        fs_ops::sync_dir_observed(&top)?;
        created.sort();
        Ok((read, created))
    }

    /// Copy what the source folder `src` (the folder `below` names under the
    /// source `from_rel`) holds into the stage folder `stage`, as
    /// [`copy_subtree`](Self::copy_subtree) takes its entries
    /// ([`copied_entry`](Self::copied_entry)): each folder by an exclusive
    /// `mkdir` in `stage`, filled, then synced; each file by
    /// [`stage_file`](Self::stage_file). Each folder is opened from its
    /// parent's handle without following a link, as the folder the look at
    /// its name found, else the copy changed.
    fn stage_tree(
        &self,
        src: &cap_std::fs::Dir,
        from_rel: &std::path::Path,
        below: &std::path::Path,
        stage: &cap_std::fs::Dir,
        dst_canon: &str,
        walk: &mut StageWalk<'_>,
    ) -> Result<()> {
        use crate::file_identity::{dir_at, open_dir_at};

        let src_rel = from_rel.join(below);
        let entries = src
            .entries()
            .map_err(|error| map_cap_err(error, &src_rel))?;
        for entry in entries {
            let entry = entry.map_err(ChanError::from)?;
            let Some((name, is_dir)) = self.copied_entry(&src_rel, &entry)? else {
                continue;
            };
            let leaf = std::ffi::OsStr::new(&name);
            let child_below = below.join(&name);
            let child_canon = format!("{dst_canon}/{name}");
            let child_rel = src_rel.join(&name);
            if is_dir {
                let node = present(dir_at(src, leaf))
                    .map_err(|error| map_cap_err(error, &child_rel))?
                    .flatten()
                    .ok_or_else(copy_changed)?;
                let child_src = open_dir_at(src, leaf, node)
                    .map_err(|error| map_cap_err(error, &child_rel))?
                    .ok_or_else(copy_changed)?;
                walk.read
                    .0
                    .insert(child_below.clone(), SourceEntry::Folder(node));
                stage
                    .create_dir(leaf)
                    .map_err(|error| map_cap_err(error, &child_rel))?;
                let child_stage = stage
                    .open_dir(leaf)
                    .map_err(|error| map_cap_err(error, &child_rel))?;
                self.stage_tree(
                    &child_src,
                    from_rel,
                    &child_below,
                    &child_stage,
                    &child_canon,
                    walk,
                )?;
                fs_ops::sync_dir_observed(&child_stage)?;
            } else {
                if (walk.cancelled)() {
                    return Err(ChanError::Cancelled);
                }
                let file = self.open_copied_file(&fs_ops::rel_path_text(&child_rel))?;
                let id = self.stage_file(file, stage, &child_canon, walk.cancelled)?;
                walk.read.0.insert(child_below, SourceEntry::File(id));
                walk.created.push(child_canon);
            }
        }
        Ok(())
    }

    /// Copy the opened source file `file` into the stage folder `folder`
    /// under the last name of `dst_canon`, the file's final path, which the
    /// budget, the UTF-8 policy and a refusal go by: through the bounded
    /// reader into an atomic temporary made in `folder`, synced and named
    /// there, which syncs `folder` ([`write_atomic_stream_into`]). The file's
    /// handle must have the identity and marks once the read ends, however
    /// it ends, that it had before the first byte, else the copy changed;
    /// then the staged file is read back ([`read_back`]). Answers the
    /// identity the source was read with.
    ///
    /// [`write_atomic_stream_into`]: Self::write_atomic_stream_into
    fn stage_file(
        &self,
        file: CopiedFile,
        folder: &cap_std::fs::Dir,
        dst_canon: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<crate::file_identity::FileId> {
        use sha2::{Digest, Sha256};

        let CopiedFile {
            path,
            mut reader,
            held,
            before,
        } = file;
        let leaf = std::path::Path::new(dst_canon)
            .file_name()
            .ok_or(ChanError::PathEmpty)?;
        let mut digest = Sha256::new();
        // The stage is this copy's alone, so nothing can take its folder's
        // place: the folder's handle is the whole check.
        self.write_atomic_stream_into(
            folder,
            || true,
            dst_canon,
            AtomicWriteKind::Bytes,
            |sink| {
                #[cfg(any(test, feature = "test-hooks"))]
                staged_copy_hooks::run(
                    staged_copy_hooks::Point::Reading,
                    &self.root_path.join(&path),
                );
                #[cfg(not(any(test, feature = "test-hooks")))]
                let _ = &path;
                let fed = feed_copied_bytes(&mut reader, sink, &mut |chunk| {
                    if cancelled() {
                        return Err(ChanError::Cancelled);
                    }
                    digest.update(chunk);
                    Ok(())
                });
                // Compared whatever the feed answered: a write that shortened
                // the file ends the read with the read's own error first.
                let after = crate::file_identity::file_of_handle(&held).map_err(ChanError::from)?;
                if after != Some(before) {
                    return Err(copy_changed());
                }
                fed
            },
        )
        .map_err(|failure| failure.error)?;
        #[cfg(any(test, feature = "test-hooks"))]
        staged_copy_hooks::run(
            staged_copy_hooks::Point::Readback,
            &self.root_path.join(dst_canon),
        );
        read_back(folder, leaf, dst_canon, &digest.finalize())?;
        Ok(before)
    }

    /// Publish `staged` at its destination without replacing anything, in
    /// this order: the root is checked; the folder `staged` was made in must
    /// be the folder its destination's path names now
    /// ([`fs_ops::named_folder`]), else the copy changed and nothing is
    /// published or made; the stage, read again, must equal its sealed
    /// manifest, and the source, read again, the manifest it was read with
    /// (a file added, removed, replaced or written under a copied folder
    /// counts), else the copy changed; then the stage takes the
    /// destination's name through the folder's handle
    /// ([`crate::no_replace::publish`]), answered as
    /// [`publish_copy`](Self::publish_copy) answers; then the folder that
    /// holds the name is synced, for a file and a tree alike, and the root
    /// is checked again. A publication that fails drops `staged`, which
    /// removes the stage before the answer; one that succeeds leaves nothing
    /// of the stage.
    pub(crate) fn publish_staged_copy(&self, staged: StagedCopy) -> Result<CopyOutcome> {
        use crate::no_replace::{publish, PrivateStage};

        self.ensure_root_available()?;
        let to_rel = self.rel(&staged.to)?;
        if fs_ops::named_folder(&self.dir(), &to_rel, &staged.stage.folder)?.is_none() {
            return Err(copy_changed());
        }
        if !staged.stage_is_sealed()? {
            return Err(copy_changed());
        }
        if self.read_copy_source(&staged.source_path)?.as_ref() != Some(&staged.source) {
            return Err(copy_changed());
        }
        let StagedCopy {
            mut stage,
            to,
            to_leaf,
            file,
            created,
            ..
        } = staged;
        let entry = if file {
            std::path::Path::new(&stage.leaf).join(&to_leaf)
        } else {
            std::path::PathBuf::from(&stage.leaf)
        };
        let published = publish(
            &stage.folder,
            PrivateStage::claimed(&entry),
            std::path::Path::new(&to_leaf),
        );
        let base = to_rel.parent().unwrap_or(std::path::Path::new(""));
        self.copy_publication_answer(published, base, &to)?;
        stage.published(file);
        #[cfg(any(test, feature = "test-hooks"))]
        staged_copy_hooks::run(staged_copy_hooks::Point::Named, &self.root_path.join(&to));
        fs_ops::sync_dir_observed(&stage.folder)?;
        self.ensure_root_available()?;
        Ok(CopyOutcome { created })
    }

    /// The source at `path` now, read as a staged copy reads it
    /// ([`SourceManifest`]), with no byte read: `None` where it is not a
    /// source a copy takes whole, gone, a symlink or a special file, or a
    /// folder that holds one, or where an entry went between a listing and
    /// its look. A name that is not UTF-8 is read like any other, so the
    /// manifest holds it and differs from every sealed one, since a staging
    /// refuses such a name.
    fn read_copy_source(&self, path: &str) -> Result<Option<SourceManifest>> {
        use crate::file_identity::{dir_at, file_at, open_dir_at};

        let from_rel = self.rel(path)?;
        let leaf = from_rel.file_name().ok_or(ChanError::PathEmpty)?;
        let looked = |error| map_cap_err(error, &from_rel);
        let dir = self.dir();
        let parent = match from_rel.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => present(dir.open_dir(parent)),
            None => dir.try_clone().map(Some),
        }
        .map_err(looked)?;
        let Some(parent) = parent else {
            return Ok(None);
        };
        let mut read = SourceManifest::default();
        if let Some(file) = present(file_at(&parent, leaf)).map_err(looked)?.flatten() {
            read.0
                .insert(std::path::PathBuf::new(), SourceEntry::File(file));
            return Ok(Some(read));
        }
        let Some(node) = present(dir_at(&parent, leaf)).map_err(looked)?.flatten() else {
            return Ok(None);
        };
        let Some(folder) = present(open_dir_at(&parent, leaf, node))
            .map_err(looked)?
            .flatten()
        else {
            return Ok(None);
        };
        read.0
            .insert(std::path::PathBuf::new(), SourceEntry::Folder(node));
        Ok(
            read_source_tree(&folder, &from_rel, std::path::Path::new(""), &mut read)?
                .then_some(read),
        )
    }

    /// Finder-style collision-free destination name for pasting `name`
    /// into `dest_dir`.
    pub(crate) fn resolve_free_name(&self, dest_dir: &str, name: &str) -> Result<String> {
        self.resolve_free_name_excluding(dest_dir, name, &Default::default())
    }

    pub(crate) fn resolve_free_name_excluding(
        &self,
        dest_dir: &str,
        name: &str,
        reserved: &std::collections::HashSet<String>,
    ) -> Result<String> {
        let base_dir = canonical_posix(dest_dir);
        let prefix = if base_dir.is_empty() {
            String::new()
        } else {
            format!("{base_dir}/")
        };
        let (stem, ext) = split_name_ext(name);
        let folded: std::collections::HashSet<_> =
            reserved.iter().map(|path| path.to_uppercase()).collect();
        for n in 0..=10_000 {
            let candidate = if n == 0 {
                format!("{prefix}{name}")
            } else {
                format!("{prefix}{}", beside_name(&stem, &ext, n))
            };
            if (folded.is_empty() || !folded.contains(&candidate.to_uppercase()))
                && !self.path_exists_any(&candidate)?
            {
                return Ok(candidate);
            }
        }
        Err(ChanError::Io(format!(
            "could not find a free name for {name} in {dest_dir}"
        )))
    }

    /// Existence check for collision resolution: true if a file OR
    /// directory (or any non-regular node) occupies `rel`.
    fn path_exists_any(&self, rel: &str) -> Result<bool> {
        let rel_path = self.rel(rel)?;
        match self.dir().symlink_metadata(&rel_path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(map_cap_err(error, &rel_path)),
        }
    }
}

/// The `n`th name tried beside a taken `<stem><ext>`: `<stem> copy<ext>`,
/// then `<stem> copy 2<ext>`, `<stem> copy 3<ext>`, and so on.
fn beside_name(stem: &str, ext: &str, n: u32) -> String {
    if n == 1 {
        format!("{stem} copy{ext}")
    } else {
        format!("{stem} copy {n}{ext}")
    }
}

/// [`beside_name`] for a leaf name as the filesystem holds it. A name that
/// is not UTF-8 has no extension to keep and gets the suffix at its end.
pub(crate) fn beside_leaf(leaf: &std::ffi::OsStr, n: u32) -> std::ffi::OsString {
    match leaf.to_str() {
        Some(name) => {
            let (stem, ext) = split_name_ext(name);
            beside_name(&stem, &ext, n).into()
        }
        None => {
            let mut name = leaf.to_os_string();
            name.push(beside_name("", "", n));
            name
        }
    }
}

/// How many names [`RootedFs::put_back`] tries beside a taken one. Each try
/// asks for the first free name again, so only a writer that keeps taking
/// that name in the instant before each try can exhaust them.
const PUT_BACK_ATTEMPTS: usize = 16;

/// How many names past the asked one [`move_to_free_name`] tries, as many as
/// [`RootedFs::resolve_free_name`] looks at.
const FREE_NAME_ATTEMPTS: u32 = 10_000;

/// Where [`move_to_free_name`] put an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FreeName {
    /// Under the name it was asked to take.
    AtName,
    /// Beside that name, which another entry had, under this leaf.
    Beside(std::ffi::OsString),
}

/// Move the live entry `from`, relative to `from_dir`, to the name `leaf` in
/// the folder `parent`, or, where another entry has that name, to the first
/// free name beside it, named as [`RootedFs::resolve_free_name`] names one
/// (`<stem> copy<ext>`, then `<stem> copy 2<ext>`, ...). A name beside
/// `leaf` that would be too long is shortened ([`beside_leaf_within`]): to
/// 255 bytes before it is tried, and shorter whenever the filesystem refuses
/// it as too long. Each name is tried by
/// [`crate::no_replace::move_to_visible`] itself rather than looked at
/// first, so nothing at any name is replaced, a name taken in between is
/// passed by, and a folder moves whole; after 10 000 taken names the answer
/// is `ErrorKind::AlreadyExists`. Both handles must be on one filesystem.
///
/// `from` is a name only the caller owns, and the entry never passes under
/// another private name: it is at `from`, at the name answered, or, for a
/// file on a filesystem without a no-replace rename, linked under both for
/// the moment between its link and the removal of `from`. A process that
/// dies in that moment leaves both names, and the caller's next move from
/// `from` finds the name already holding the very entry, by identity,
/// removes `from` and answers that name. On an error the entry is still at
/// `from`.
pub(crate) fn move_to_free_name(
    from_dir: &cap_std::fs::Dir,
    from: &std::path::Path,
    parent: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
) -> std::io::Result<FreeName> {
    move_to_first_free(from_dir, from, parent, leaf, 0).map(|(n, name)| {
        if n == 0 {
            FreeName::AtName
        } else {
            FreeName::Beside(name)
        }
    })
}

/// [`move_to_free_name`] that never takes `leaf` itself: the entry goes to
/// the first free name beside it (`<stem> copy<ext>`, then `<stem> copy
/// 2<ext>`, ...), which is answered, so what it holds is never read as the
/// entry that had `leaf`.
pub(crate) fn move_to_free_sibling(
    from_dir: &cap_std::fs::Dir,
    from: &std::path::Path,
    parent: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
) -> std::io::Result<std::ffi::OsString> {
    move_to_first_free(from_dir, from, parent, leaf, 1).map(|(_, name)| name)
}

/// Whether `name` of `parent` is another name of the entry `from` of
/// `from_dir`, which is not a directory, looked at without following a
/// link: the same device and inode, and, since the caller is about to
/// remove `from` on this answer, what two names of one entry cannot fail to
/// show and a chance equal pair on a filesystem whose inode numbers are not
/// unique would have to fake as well: a link count of two or more on
/// `from`, and one length and one modification time under both names.
#[cfg(unix)]
fn is_linked_at(
    from_dir: &cap_std::fs::Dir,
    from: &std::path::Path,
    parent: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
) -> bool {
    use crate::file_identity::NodeId;
    let (Ok(own), Ok(there)) = (
        from_dir.symlink_metadata(from),
        parent.symlink_metadata(name),
    ) else {
        return false;
    };
    use cap_std::fs::MetadataExt as _;
    !own.is_dir()
        && NodeId::from_metadata(&own) == NodeId::from_metadata(&there)
        && own.nlink() >= 2
        && own.len() == there.len()
        && (own.mtime(), own.mtime_nsec()) == (there.mtime(), there.mtime_nsec())
}

/// Off Unix every move is one rename, which leaves no second name.
#[cfg(not(unix))]
fn is_linked_at(
    _from_dir: &cap_std::fs::Dir,
    _from: &std::path::Path,
    _parent: &cap_std::fs::Dir,
    _name: &std::ffi::OsStr,
) -> bool {
    false
}

/// The name, `leaf` or one beside it, under which `parent` holds the entry
/// `from` of `from_dir`, which is not a directory, a second time: where a
/// [`move_to_free_name`] that died between its link and its unlink left it.
/// The names are looked at in the order that move tries them, up to the
/// first that nothing has, past which no such move got.
pub(crate) fn linked_free_name(
    from_dir: &cap_std::fs::Dir,
    from: &std::path::Path,
    parent: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
) -> Option<std::ffi::OsString> {
    for n in 0..=FREE_NAME_ATTEMPTS {
        let name = if n == 0 {
            leaf.to_os_string()
        } else {
            beside_leaf_within(leaf, n, NAME_MAX_BYTES)
        };
        if parent.symlink_metadata(&name).is_err() {
            return None;
        }
        if is_linked_at(from_dir, from, parent, &name) {
            return Some(name);
        }
    }
    None
}

/// The moves of [`move_to_free_name`] and [`move_to_free_sibling`], from
/// the `first`th name on (0 is `leaf` itself), answering which name took
/// the entry.
fn move_to_first_free(
    from_dir: &cap_std::fs::Dir,
    from: &std::path::Path,
    parent: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
    first: u32,
) -> std::io::Result<(u32, std::ffi::OsString)> {
    use std::io::{Error, ErrorKind};

    for n in first..=FREE_NAME_ATTEMPTS {
        let mut limit = NAME_MAX_BYTES;
        loop {
            let name = if n == 0 {
                leaf.to_os_string()
            } else {
                beside_leaf_within(leaf, n, limit)
            };
            #[cfg(test)]
            let moved = if name_limits::refuses(&name) {
                Err(Error::from(ErrorKind::InvalidFilename))
            } else {
                crate::no_replace::move_to_visible(
                    from_dir,
                    from,
                    parent,
                    std::path::Path::new(&name),
                )
            };
            #[cfg(not(test))]
            let moved = crate::no_replace::move_to_visible(
                from_dir,
                from,
                parent,
                std::path::Path::new(&name),
            );
            let error = match moved {
                Ok(()) => return Ok((n, name)),
                Err(error) => error,
            };
            match error.kind() {
                // The name is taken: by this very entry where a move that
                // died between its link and its unlink left it there, and
                // then only its own name is left to remove.
                ErrorKind::AlreadyExists if is_linked_at(from_dir, from, parent, &name) => {
                    from_dir.remove_file(from)?;
                    return Ok((n, name));
                }
                ErrorKind::AlreadyExists => break,
                // A filesystem whose names are shorter than 255 bytes: the
                // same name, shorter, until it fits or nothing is left of
                // the stem to take.
                ErrorKind::InvalidFilename if n > 0 => {
                    let shorter = name.len().saturating_sub(SHORTEN_STEP);
                    if beside_leaf_within(leaf, n, shorter).len() >= name.len() {
                        return Err(error);
                    }
                    limit = shorter;
                }
                _ => return Err(error),
            }
        }
    }
    Err(Error::new(
        ErrorKind::AlreadyExists,
        "every name tried beside it was taken",
    ))
}

/// A filesystem that takes shorter names than this one does, for a test:
/// while a limit is forced on a thread, [`move_to_free_name`] on that thread
/// answers a longer name as the filesystem would, refused as too long.
#[cfg(test)]
pub(crate) mod name_limits {
    use std::cell::Cell;

    thread_local! {
        static LIMIT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Ends the limit when dropped.
    pub(crate) struct Forced(());

    impl Drop for Forced {
        fn drop(&mut self) {
            LIMIT.with(|limit| limit.set(None));
        }
    }

    /// Refuse every name longer than `bytes` on this thread until the
    /// guard drops.
    #[must_use = "the limit holds until the guard drops"]
    pub(crate) fn force(bytes: usize) -> Forced {
        LIMIT.with(|limit| limit.set(Some(bytes)));
        Forced(())
    }

    pub(super) fn refuses(name: &std::ffi::OsStr) -> bool {
        LIMIT.with(|limit| limit.get().is_some_and(|bytes| name.len() > bytes))
    }
}

/// The longest name, in bytes, [`move_to_free_name`] tries before any
/// refusal: what Linux, the BSDs and macOS take for one name, and no more
/// UTF-16 units than Windows takes, since a character never needs more
/// UTF-16 units than UTF-8 bytes.
pub(crate) const NAME_MAX_BYTES: usize = 255;

/// How many bytes shorter each try after a name refused as too long is.
const SHORTEN_STEP: usize = 16;

/// [`beside_leaf`] no longer than `limit` bytes. A longer one keeps its
/// ` copy` or ` copy <n>` and, where room is left for any of the stem, its
/// extension, and gives up the end of its stem, cut between two characters:
/// a stem of `limit` bytes or more at the start of `leaf` names it still. A
/// name that is not UTF-8 is read lossily first, which only a name shorter
/// than `limit` can avoid.
pub(crate) fn beside_leaf_within(
    leaf: &std::ffi::OsStr,
    n: u32,
    limit: usize,
) -> std::ffi::OsString {
    let whole = beside_leaf(leaf, n);
    if whole.len() <= limit {
        return whole;
    }
    let name = leaf.to_string_lossy();
    let suffix = beside_name("", "", n);
    let (stem, ext) = match split_name_ext(&name) {
        (stem, ext) if suffix.len() + ext.len() < limit => (stem, ext),
        _ => (name.into_owned(), String::new()),
    };
    let room = limit.saturating_sub(suffix.len() + ext.len());
    let mut cut = room.min(stem.len());
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    beside_name(&stem[..cut], &ext, n).into()
}

/// Where [`RootedFs::put_back`] put an entry.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PutBack {
    /// Under its own name.
    AtName,
    /// Under this root-relative name beside its own, which another entry
    /// had taken.
    Beside(String),
}

/// Why [`RootedFs::move_entry`] or [`RootedFs::move_aside`] moved nothing.
/// The source is under its own name again, unless `Other` says where it is.
#[derive(Debug)]
pub(crate) enum MoveRefused {
    /// The destination has an entry, which was kept.
    Taken {
        /// The root-relative name the source has now, when its own name was
        /// taken while the move ran.
        kept_beside: Option<String>,
    },
    /// The call that stopped the move; `ErrorKind::CrossesDevices` is a
    /// destination on another filesystem and `ErrorKind::NotFound` a source
    /// that was not there.
    Io(std::io::Error),
    Other(ChanError),
}

impl MoveRefused {
    /// The error a caller answers, naming the destination as `to`.
    pub(crate) fn into_error(self, to: &str) -> ChanError {
        match self {
            Self::Taken { kept_beside: None } => ChanError::PathAlreadyExists(to.to_string()),
            Self::Taken {
                kept_beside: Some(beside),
            } => ChanError::PathAlreadyExists(format!(
                "{to}; the source's own name was taken meanwhile and it is kept as {beside}"
            )),
            Self::Io(error) => ChanError::from(error),
            Self::Other(error) => error,
        }
    }
}

/// What the workspace found at a rename's destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameDestination {
    /// Nothing: the commit must refuse whatever appears there meanwhile.
    Absent,
    /// The source itself: the same path, a case-only spelling of it, or on
    /// Unix a hard link to it (identity is device and inode there);
    /// `directory` says whether the source is a directory.
    Source { directory: bool },
}

/// What [`RootedFs::plan_rename`] recorded of a rename's two ends: the two
/// paths as the caller spelled them, the destination's class, whether the
/// two paths are the same path, the source by its identity (a regular file
/// with the marks a write moves, or a folder), and the folder that holds
/// the destination's name by its identity. It holds no handle.
#[derive(Clone, Debug)]
pub(crate) struct RenameLook {
    from: String,
    to: String,
    destination: RenameDestination,
    same_path: bool,
    source: SourceEntry,
    folder: crate::file_identity::NodeId,
}

impl RenameLook {
    /// What the plan found at the destination.
    pub(crate) fn destination(&self) -> RenameDestination {
        self.destination
    }

    /// Whether the source is a folder; it is a regular file otherwise.
    pub(crate) fn is_folder(&self) -> bool {
        matches!(self.source, SourceEntry::Folder(_))
    }

    /// Whether the two paths are the same path, which no rename moves.
    pub(crate) fn is_noop(&self) -> bool {
        self.same_path
    }

    /// The folder that holds the destination's name, by its identity as
    /// the plan read it from the handle it opened that folder with.
    pub(crate) fn folder(&self) -> crate::file_identity::NodeId {
        self.folder
    }
}

/// What [`RootedFs::look_removal`] recorded of a removal's source: the
/// source by its identity (a regular file with the marks a write moves, or a
/// folder) and the folder that holds its name by its identity. It holds no
/// handle.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RemovalLook {
    source: SourceEntry,
    parent: crate::file_identity::NodeId,
}

impl RemovalLook {
    /// Whether the source is a folder; it is a regular file otherwise.
    pub(crate) fn is_folder(&self) -> bool {
        matches!(self.source, SourceEntry::Folder(_))
    }

    /// The length of a regular file source as the look read it; 0 for a
    /// folder.
    pub(crate) fn file_len(&self) -> u64 {
        match self.source {
            SourceEntry::File(file) => file.len(),
            SourceEntry::Folder(_) => 0,
        }
    }

    /// The folder that holds the source's name.
    pub(crate) fn parent(&self) -> crate::file_identity::NodeId {
        self.parent
    }

    /// The source's own entry, which a write to a file does not change.
    pub(crate) fn node(&self) -> crate::file_identity::NodeId {
        match self.source {
            SourceEntry::File(file) => file.node(),
            SourceEntry::Folder(node) => node,
        }
    }

    /// Whether `leaf` in `parent` still holds the source, by one look that
    /// follows no final link: a folder the same folder, a file the same file
    /// and still a regular file, whatever was written to it since. A name
    /// that holds nothing or another entry does not.
    pub(crate) fn holds(
        &self,
        parent: &cap_std::fs::Dir,
        leaf: &std::ffi::OsStr,
    ) -> std::io::Result<bool> {
        use crate::file_identity::{dir_at, file_at};

        match self.source {
            SourceEntry::File(file) => present(file_at(parent, leaf))
                .map(|now| now.flatten().is_some_and(|now| now.node() == file.node())),
            SourceEntry::Folder(node) => {
                present(dir_at(parent, leaf)).map(|now| now.flatten() == Some(node))
            }
        }
    }
}

/// A copy's stage directory beside its destination. Dropping it removes the
/// stage, best effort and logged on failure, unless it was published or
/// discarded, so a copy that unwinds between creating the stage and
/// publishing it strands nothing.
pub(crate) struct CopyStage<'a> {
    fs: &'a RootedFs,
    name: String,
    rel: std::path::PathBuf,
    armed: bool,
}

impl CopyStage<'_> {
    /// The stage's root-relative name.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The stage's validated root-relative path.
    pub(crate) fn rel(&self) -> &std::path::Path {
        &self.rel
    }

    /// The stage itself became the destination; nothing is left to remove.
    pub(crate) fn published(mut self) {
        self.armed = false;
    }

    /// Remove the stage of a copy that failed and return the error to report,
    /// with any cleanup failure folded into it, so a failed copy that leaves
    /// its stage behind says so.
    pub(crate) fn discard(mut self, error: ChanError) -> ChanError {
        self.armed = false;
        match self.fs.remove_tree(&self.name) {
            Ok(()) => error,
            Err(cleanup) => fold_stage_cleanup(error, &self.name, cleanup),
        }
    }
}

/// `error`, the failure of a copy, with `cleanup`, the failure to remove its
/// stage `stage`, folded in, so a failed copy that leaves its stage behind
/// says so: `NotFound` where either is one, `Io` otherwise.
fn fold_stage_cleanup(error: ChanError, stage: &str, cleanup: ChanError) -> ChanError {
    let message = format!("{error}; failed to remove temporary copy {stage}: {cleanup}");
    if matches!(error, ChanError::NotFound(_)) || matches!(cleanup, ChanError::NotFound(_)) {
        ChanError::NotFound(message)
    } else {
        ChanError::Io(message)
    }
}

/// Whether a copy leaves the entry `name` of a source folder out: a
/// reserved write temporary, or a VCS or app control folder, which a copy
/// never duplicates.
fn skipped_by_copy(name: &std::ffi::OsStr) -> bool {
    fs_ops::is_atomic_write_temp_name(&name.to_string_lossy())
        || matches!(name.to_str(), Some(".chan" | ".git" | ".hg"))
}

/// Feed `sink` every chunk `reader` streams, `each` seeing each chunk
/// before the sink takes it: a source over the sink's budget is refused
/// before any chunk is read.
fn feed_copied_bytes(
    reader: &mut BoundedFileReader,
    sink: &mut dyn AtomicWriteSink,
    each: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if reader.stat().size > sink.limit() {
        return Err(ChanError::WriteTooLarge {
            kind: "bytes",
            size: reader.stat().size,
            limit: sink.limit(),
        });
    }
    for chunk in reader.by_ref() {
        let chunk = chunk?;
        each(&chunk)?;
        sink.write_chunk(&chunk)?;
    }
    Ok(())
}

/// The answer of a staged copy whose source or stage is no longer what it
/// read or sealed, and of a planned rename whose source or destination
/// folder is no longer what its plan recorded: the write conflict a copy
/// that lost its destination gives, with no time, since no file at the
/// destination is the cause.
fn copy_changed() -> ChanError {
    ChanError::WriteConflict {
        current_mtime_ns: None,
    }
}

/// `error`, from an open of a source a staged copy recorded, as the copy
/// changed where the name holds nothing, or no longer a regular file or a
/// folder.
fn changed_if_gone(error: ChanError) -> ChanError {
    match error {
        ChanError::NotFound(_) | ChanError::SpecialFile { .. } => copy_changed(),
        error => error,
    }
}

/// `looked`, with a name that holds nothing, or a folder on its way that is
/// not one, as `None`.
fn present<T>(looked: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match looked {
        Ok(found) => Ok(Some(found)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The folder that holds the last name of `rel_path` under the root handle
/// `dir`, opened by its path as this root's opens resolve one, and that
/// name.
fn parent_of<'a>(
    dir: &cap_std::fs::Dir,
    rel_path: &'a std::path::Path,
) -> Result<(cap_std::fs::Dir, &'a std::ffi::OsStr)> {
    let leaf = rel_path.file_name().ok_or(ChanError::PathEmpty)?;
    let parent = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => dir.open_dir(parent),
        None => dir.try_clone(),
    }
    .map_err(|error| map_cap_err(error, rel_path))?;
    Ok((parent, leaf))
}

/// Read what the source folder `folder`, the folder `below` names under
/// the source `from_rel`, holds into `read`, as a staged copy reads it:
/// each entry a copy takes ([`skipped_by_copy`]) by its identity, looked
/// at through `folder`'s handle without following a link, and each folder
/// opened from that handle as the folder the look found. `false` where an
/// entry is one no copy takes (a symlink, a special file) or went between
/// the listing and its look.
fn read_source_tree(
    folder: &cap_std::fs::Dir,
    from_rel: &std::path::Path,
    below: &std::path::Path,
    read: &mut SourceManifest,
) -> Result<bool> {
    use crate::file_identity::{dir_at, file_at, open_dir_at};

    let rel = from_rel.join(below);
    let looked = |error| map_cap_err(error, &rel);
    for entry in folder.entries().map_err(looked)? {
        let entry = entry.map_err(looked)?;
        let name = entry.file_name();
        if skipped_by_copy(&name) {
            continue;
        }
        let child = below.join(&name);
        let Some(kind) = present(entry.file_type()).map_err(looked)? else {
            return Ok(false);
        };
        if kind.is_dir() {
            let Some(node) = present(dir_at(folder, &name)).map_err(looked)?.flatten() else {
                return Ok(false);
            };
            let Some(inner) = present(open_dir_at(folder, &name, node))
                .map_err(looked)?
                .flatten()
            else {
                return Ok(false);
            };
            read.0.insert(child.clone(), SourceEntry::Folder(node));
            if !read_source_tree(&inner, from_rel, &child, read)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            let Some(file) = present(file_at(folder, &name)).map_err(looked)?.flatten() else {
                return Ok(false);
            };
            read.0.insert(child, SourceEntry::File(file));
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Read the staged file `leaf` of `folder` whole, through a handle of its
/// own, and compare its SHA-256 with `digest`, taken of the bytes as they
/// were copied: another is an `Io` error naming `rel`, the file's final
/// path.
fn read_back(
    folder: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
    rel: &str,
    digest: &[u8],
) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;

    let mut file = folder
        .open(leaf)
        .map_err(|error| map_cap_err(error, std::path::Path::new(rel)))?;
    let mut read = Sha256::new();
    let mut chunk = vec![0u8; crate::workspace::BINARY_STREAM_CHUNK_SIZE];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => read.update(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(ChanError::from(error)),
        }
    }
    if read.finalize().as_slice() == digest {
        return Ok(());
    }
    Err(ChanError::Io(format!(
        "the staged copy of {rel} does not read back as the bytes copied"
    )))
}

/// The folder copies are staged into, as
/// [`Workspace::copy_folder`](crate::Workspace::copy_folder) opened it: one
/// handle of an existing folder, shared by every clone and by every
/// [`StagedCopy`] staged into it, so a batch of copies into one folder
/// holds one descriptor of it, closed when the last of them is gone; and
/// the folder's path. On Windows the handle does not share delete, so the
/// folder cannot be renamed or removed while any of them lives.
#[derive(Clone)]
pub struct CopyFolder {
    dir: Arc<cap_std::fs::Dir>,
    rel: String,
}

impl CopyFolder {
    /// The folder's workspace-relative path, its components joined by `/`,
    /// `""` for the root.
    pub fn path(&self) -> &str {
        &self.rel
    }

    /// Whether this is the folder that holds the last name of `to`.
    fn holds(&self, to: &std::path::Path) -> bool {
        let parent = to.parent().unwrap_or(std::path::Path::new(""));
        fs_ops::rel_path_text(parent) == self.rel
    }
}

impl std::fmt::Debug for CopyFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopyFolder")
            .field("path", &self.rel)
            .finish_non_exhaustive()
    }
}

/// What a staged copy will read, as
/// [`Workspace::copy_source`](crate::Workspace::copy_source) looked at it
/// before any byte was read: the source's path, and its kind with its
/// identity, a regular file with the marks a write moves (length,
/// modification time, change time) or a folder. It holds no handle.
#[derive(Clone, Debug)]
pub struct CopySource {
    path: String,
    entry: SourceEntry,
}

impl CopySource {
    /// The source's workspace-relative path, its components joined by `/`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether the source is a folder; it is a regular file otherwise.
    pub fn is_folder(&self) -> bool {
        matches!(self.entry, SourceEntry::Folder(_))
    }
}

/// One entry of a copy's source, by its identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceEntry {
    /// A regular file, with its length, modification time and change time.
    File(crate::file_identity::FileId),
    /// A folder.
    Folder(crate::file_identity::NodeId),
}

/// A copy's source as a staged copy read it: every entry the copy took, by
/// its path below the source (the empty path for the source itself), a
/// file with the marks it was read at, a folder by its identity.
#[derive(Debug, Default, PartialEq, Eq)]
struct SourceManifest(std::collections::BTreeMap<std::path::PathBuf, SourceEntry>);

/// The source of a staged copy, opened as its record says it is.
enum OpenedSource {
    File(CopiedFile),
    Folder {
        dir: cap_std::fs::Dir,
        node: crate::file_identity::NodeId,
    },
}

/// A source file opened for a staged copy: its bounded reader; a second
/// handle of the same open file, which lives past the reader's own after
/// the last byte; and the identity and marks that handle had before the
/// first byte.
struct CopiedFile {
    path: String,
    reader: BoundedFileReader,
    held: std::fs::File,
    before: crate::file_identity::FileId,
}

/// What a staged copy's walk carries down: the source as read, the final
/// paths of the files made, and the cancel.
struct StageWalk<'a> {
    read: &'a mut SourceManifest,
    created: &'a mut Vec<String>,
    cancelled: &'a dyn Fn() -> bool,
}

/// A staged copy's stage directory, made in the destination's folder
/// through that folder's shared handle ([`CopyFolder`]), a clone of which it
/// holds. Dropping it removes the stage tree through that handle, on the
/// dropping thread, best effort and logged, unless it was published or
/// discarded.
struct HeldStage {
    folder: Arc<cap_std::fs::Dir>,
    leaf: std::ffi::OsString,
    /// The stage's root-relative path when it was made.
    name: String,
    armed: bool,
}

impl HeldStage {
    fn remove(&self) -> Result<()> {
        self.folder
            .remove_dir_all(&self.leaf)
            .map_err(|error| map_cap_err(error, std::path::Path::new(&self.name)))
    }

    /// Remove the stage of a copy that failed with `error`, and answer that
    /// error, a removal that fails folded in ([`fold_stage_cleanup`]).
    fn discard(mut self, error: ChanError) -> ChanError {
        self.armed = false;
        match self.remove() {
            Ok(()) => error,
            Err(cleanup) => fold_stage_cleanup(error, &self.name, cleanup),
        }
    }

    /// The stage was published: a tree's stage is the destination now, and
    /// a file's stage, emptied, is removed, best effort and logged, since
    /// the copy has landed.
    fn published(&mut self, file: bool) {
        self.armed = false;
        if file {
            if let Err(error) = self.folder.remove_dir(&self.leaf) {
                tracing::warn!(stage = %self.name, %error, "removing an emptied copy stage failed");
            }
        }
    }
}

impl Drop for HeldStage {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = self.remove() {
                tracing::warn!(stage = %self.name, %error, "removing an unpublished copy stage failed");
            }
        }
    }
}

/// A copy staged by [`Workspace::stage_copy`](crate::Workspace::stage_copy)
/// and not yet published: a clone of the shared handle of the folder that
/// holds the destination's name ([`CopyFolder`]), the name of the stage
/// made in it, the stage's manifest as sealed, the source's as read, and the
/// paths the publication will create. It borrows nothing, so it can be kept
/// across a gap and moved to another thread, and it holds no handle of its
/// own: none of the stage, of the source, or of the folder beyond the
/// shared one. Only
/// [`Workspace::publish_staged_copy`](crate::Workspace::publish_staged_copy)
/// publishes it.
///
/// Dropping it unpublished removes the stage tree through the folder's
/// handle, on the dropping thread, by blocking filesystem calls, best
/// effort, a failure logged as a warning; [`discard`](Self::discard)
/// removes it and answers a failure.
pub struct StagedCopy {
    stage: HeldStage,
    to: String,
    to_leaf: std::ffi::OsString,
    /// Whether the source is a file, staged under the destination's name
    /// inside the stage; a folder's stage is the copied folder itself.
    file: bool,
    sealed: crate::no_replace::Manifest,
    source_path: String,
    source: SourceManifest,
    created: Vec<String>,
}

impl StagedCopy {
    /// The destination's workspace-relative path.
    pub fn destination(&self) -> &str {
        &self.to
    }

    /// The paths the publication will create, workspace-relative and
    /// sorted, as [`CopyOutcome::created`] lists them: the destination for a
    /// file, and each regular file of the copied tree for a folder.
    pub fn created(&self) -> &[String] {
        &self.created
    }

    /// Remove the stage through the destination folder's handle. A removal
    /// that fails is the error, `NotFound` where the stage is gone and `Io`
    /// otherwise, naming the stage, and what is left of it stays.
    pub fn discard(self) -> Result<()> {
        let StagedCopy { mut stage, .. } = self;
        stage.armed = false;
        stage.remove().map_err(|cleanup| {
            let message = format!("failed to remove temporary copy {}: {cleanup}", stage.name);
            if matches!(cleanup, ChanError::NotFound(_)) {
                ChanError::NotFound(message)
            } else {
                ChanError::Io(message)
            }
        })
    }

    /// Whether the stage, read again through the folder's handle, is the
    /// stage as sealed. A stage gone, or one that holds anything but files
    /// and folders, is not.
    fn stage_is_sealed(&self) -> Result<bool> {
        match crate::no_replace::scan(&self.stage.folder, &self.stage.leaf) {
            Ok(now) => Ok(now == self.sealed),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::NotADirectory
                        | std::io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(map_cap_err(error, std::path::Path::new(&self.stage.name))),
        }
    }
}

impl std::fmt::Debug for StagedCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedCopy")
            .field("to", &self.to)
            .field("stage", &self.stage.name)
            .finish_non_exhaustive()
    }
}

impl Drop for CopyStage<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.fs.remove_tree_best_effort(&self.name);
        }
    }
}

/// SHA-256 of a text file's content as a load delivers it.
///
/// A text read (`read_text_with_stat` and its chunked form, on
/// [`crate::Workspace`] and [`crate::MiniWorkspace`]) validates UTF-8 and
/// changes nothing, so the bytes of the text it returns are the bytes of the
/// file. A conditional write that carries the hash of what its writer loaded
/// compares it with this over the file's current text: the two differ exactly
/// when the file no longer holds the bytes that writer loaded, whatever its
/// mtime says.
pub fn loaded_text_sha256(text: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

/// A write staged by
/// [`Workspace::stage_atomic_stream`](crate::Workspace::stage_atomic_stream):
/// its body is in a temporary beside its target, and nothing is published
/// until [`Workspace::commit_staged`](crate::Workspace::commit_staged) takes
/// it, which publishes it only while the target's folder is the one it was
/// staged in. Dropping it removes the temporary, which asks the workspace's
/// filesystem, so a caller on an async runtime drops it where it may block.
pub struct StagedWrite {
    rel: String,
    stream: fs_ops::StagedStream,
}

impl std::fmt::Debug for StagedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedWrite")
            .field("rel", &self.rel)
            .finish_non_exhaustive()
    }
}

/// A staged write opened in the folder its path names by
/// [`Workspace::open_stage_in_existing`](crate::Workspace::open_stage_in_existing)
/// or
/// [`Workspace::open_create_stage_in_existing`](crate::Workspace::open_create_stage_in_existing):
/// its temporary is in that folder and holds no byte yet, and it holds the
/// folder's handle, so it can be fed on another thread
/// ([`Workspace::feed_stage`](crate::Workspace::feed_stage)). Dropping it
/// unfed removes the temporary, which asks the workspace's filesystem, so a
/// caller on an async runtime drops it where it may block.
pub struct OpenStage {
    rel: String,
    kind: AtomicWriteKind,
    policy: WritePolicy,
    stream: fs_ops::OpenStream,
}

impl std::fmt::Debug for OpenStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenStage")
            .field("rel", &self.rel)
            .finish_non_exhaustive()
    }
}

/// The folders above a path, as
/// [`Workspace::missing_folders`](crate::Workspace::missing_folders) found
/// them, each workspace-relative with its components joined by `/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingFolders {
    /// The deepest folder above the path that exists, `""` for the root.
    pub existing: String,
    /// The folders between `existing` and the path that do not exist,
    /// shallowest first; empty where the path's own folder exists.
    pub missing: Vec<String>,
}

/// A folder [`Workspace::make_folder`](crate::Workspace::make_folder) made
/// by an exclusive `mkdir`, and so the caller's: its path, and the identity
/// the folder had right after the `mkdir` (device and inode, or volume and
/// file index), which only
/// [`Workspace::remove_owned_folder`](crate::Workspace::remove_owned_folder)
/// reads.
#[derive(Debug)]
pub struct OwnedFolder {
    rel: String,
    node: crate::file_identity::NodeId,
}

impl OwnedFolder {
    /// The folder's workspace-relative path.
    pub fn path(&self) -> &str {
        &self.rel
    }
}

/// What [`Workspace::make_folder`](crate::Workspace::make_folder) made or
/// found.
#[derive(Debug)]
pub enum MadeFolder {
    /// The `mkdir` made the folder: it is the caller's.
    Made(OwnedFolder),
    /// A directory, or a symlink inside the root to one, already had the
    /// name: nothing was made, and nothing is the caller's.
    AlreadyADirectory,
}

/// What [`Workspace::remove_owned_folder`](crate::Workspace::remove_owned_folder)
/// did with an owned folder.
#[derive(Debug)]
#[must_use]
pub enum FolderRemoval {
    /// The folder was at its path, the one made and empty, and is removed.
    Removed,
    /// Nothing was removed, for this reason.
    Kept(FolderKept),
}

impl FolderRemoval {
    /// Whether the folder was removed: a caller that removes a chain of
    /// owned folders deepest first stops at the first that was not.
    pub fn is_removed(&self) -> bool {
        matches!(self, Self::Removed)
    }
}

/// Why an owned folder was not removed.
#[derive(Debug)]
pub enum FolderKept {
    /// Nothing has the folder's path any more: the folder, or a folder above
    /// it, was moved or removed, or a file took a folder's name above it.
    Gone,
    /// Another entry has the name: a directory that is not the one made, or
    /// anything that is not a directory.
    Replaced,
    /// The folder holds an entry.
    NotEmpty,
    /// The root's check, the look at the name or the removal failed with
    /// this error.
    Failed(ChanError),
}

/// What a look at a file found ([`crate::Workspace::look`]).
#[derive(Debug)]
pub enum Look {
    /// Nothing has the name: its open, or its look by name, answered
    /// not-found, with that error, while the root still answered.
    Absent(ChanError),
    /// No look was had: the file changed between the look's two stats, or
    /// a stat failed because the mount or the root does not answer. The
    /// caller changes nothing and looks again later.
    NoLook(ChanError),
    /// What has the name cannot be read as this file's text: a stat that
    /// failed otherwise, a folder on the way that cannot be opened, an
    /// entry that is not a regular file, an open or a read that failed, a
    /// file over the look's bound, or a path the text gates refuse. `stat`
    /// is the stat the look had, if any.
    CannotBeRead {
        error: ChanError,
        stat: Option<FileStat>,
    },
    /// A regular file, read whole.
    Present(LookedFile),
}

/// The words a side past the look's bound is named by
/// ([`DiskSide::words`]): none of its bytes is read, so no read's failure
/// names it.
const PAST_THE_BOUND: &str = "larger than the look's bound";

/// What one look at a file found, for a caller that names the file by its
/// bytes or, where they are not text, by its stat and the words the
/// editable-text read with its stat
/// ([`crate::Workspace::read_text_with_stat`]) fails it with
/// ([`crate::Workspace::classify_side`]).
#[derive(Debug)]
pub enum DiskSide {
    /// Nothing has the name, the root still answering: its open, or its
    /// look by name, answered not-found, with that error.
    Absent(ChanError),
    /// No look was had: the file's identity changed between the look's two
    /// stats, or a stat failed because the mount or the root does not
    /// answer. The caller changes nothing and looks again later.
    NoLook(ChanError),
    /// Refused before any byte was read: a path that does not validate, a
    /// folder on the way that cannot be opened, a look by name that fails,
    /// or an entry that is not a regular file (a directory, a symlink, a
    /// FIFO, a socket, a device, a Windows reparse point), told from its
    /// metadata with nothing opened. `error` is the one the editable-text
    /// read gives the same entry; a root that is gone or replaced is
    /// refused with the root's own error. `stat` is the look's, if it had
    /// one.
    Refused {
        error: ChanError,
        stat: Option<FileStat>,
    },
    /// A regular file whose open or read failed (its permissions refuse it,
    /// among others), with the error the editable-text read gives the same
    /// failure; or whose stat failed, or whose read gave other than its stat
    /// announced, with the look's own error. `stat` is the look's.
    Inaccessible { error: ChanError, stat: FileStat },
    /// A regular file within the look's bound, read whole.
    Within(ReadSide),
    /// A regular file past the look's bound, opened and not read.
    Past(PastSide),
}

impl DiskSide {
    /// The stat the look had: its handle's for a regular file, the name's
    /// for an entry refused from its metadata, none where it had neither.
    pub fn stat(&self) -> Option<&FileStat> {
        match self {
            Self::Absent(_) | Self::NoLook(_) => None,
            Self::Refused { stat, .. } => stat.as_ref(),
            Self::Inaccessible { stat, .. } => Some(stat),
            Self::Within(read) => Some(read.looked.stat()),
            Self::Past(past) => Some(&past.stat),
        }
    }

    /// The length and SHA-256 of the raw bytes, for a side read whole.
    pub fn raw(&self) -> Option<(u64, [u8; 32])> {
        match self {
            Self::Within(read) => Some((read.looked.bytes.len() as u64, read.looked.sha256)),
            _ => None,
        }
    }

    /// The words the side is named by where it is not text: the error of a
    /// refused or an inaccessible side, those of a side within the bound
    /// whose bytes are not text ([`ReadSide::words`]), and for a side past
    /// the bound the fixed words `larger than the look's bound`. None for
    /// an absent side, no look, and a text.
    pub fn words(&self) -> Option<&dyn std::fmt::Display> {
        match self {
            Self::Absent(_) | Self::NoLook(_) => None,
            Self::Refused { error, .. } | Self::Inaccessible { error, .. } => Some(error),
            Self::Within(read) => read
                .words
                .as_ref()
                .map(|error| error as &dyn std::fmt::Display),
            Self::Past(_) => Some(&PAST_THE_BOUND),
        }
    }
}

/// A side within the look's bound ([`DiskSide::Within`]): the regular file
/// read whole through one handle between two stats of it that agree in its
/// identity (node, length, modification and change time), that handle,
/// the folder's and the identity kept.
pub struct ReadSide {
    looked: Box<LookedFile>,
    id: crate::file_identity::FileId,
    words: Option<ChanError>,
}

impl std::fmt::Debug for ReadSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadSide")
            .field("looked", &self.looked)
            .field("words", &self.words)
            .finish_non_exhaustive()
    }
}

impl ReadSide {
    /// The look: the raw bytes, their SHA-256 and the stat.
    pub fn looked(&self) -> &LookedFile {
        &self.looked
    }

    /// The look, with its handles, for a caller that keeps it.
    pub fn into_looked(self) -> Box<LookedFile> {
        self.looked
    }

    /// The error the editable-text read with its stat fails these bytes
    /// with, none for a text: at a name the extension classifier types as
    /// nothing, `NotEditableText` where the first
    /// [`fs_ops::TEXT_SNIFF_BYTES`] do not sniff as text, as its gate's
    /// sniff reads them; otherwise the failure a text read meets in bytes
    /// that are not UTF-8.
    pub fn words(&self) -> Option<&ChanError> {
        self.words.as_ref()
    }

    /// Prove that what was read is on stable storage under its path
    /// ([`LookedFile::sync_as_read`]).
    pub fn sync_as_read(&self) -> Result<()> {
        self.looked.sync_as_read()
    }

    /// A judgment of the file the look read ([`FileJudgment`]), holding a
    /// clone of the look's own handle and the identity the look read, so
    /// it judges the file the look saw whatever holds the name now, never
    /// one an open of the name meets later.
    pub fn judgment(&self) -> Result<FileJudgment> {
        judgment_of(&self.looked.file, self.id, &self.looked.rel)
    }

    /// Whether the name, in the folder the look opened, still holds the
    /// file read, unwritten: one look at the name that reads no byte, whose
    /// identity must be the look's in node, length, modification time and
    /// change time. Nothing or anything else at the name is false; a look
    /// that fails otherwise is the error.
    pub fn still_named(&self) -> Result<bool> {
        self.looked.still_named()
    }

    /// The path the look was asked for.
    pub(crate) fn rel(&self) -> &str {
        &self.looked.rel
    }

    /// The handle the look read the file through: the file the look saw
    /// whatever holds its name now, its cursor wherever the read left it.
    pub(crate) fn file(&self) -> &cap_std::fs::File {
        &self.looked.file
    }

    /// The identity read from the handle when the look opened it.
    pub(crate) fn id(&self) -> crate::file_identity::FileId {
        self.id
    }
}

/// A side past the look's bound ([`DiskSide::Past`]): a regular file
/// opened and stated with none of its bytes read, kept open with its folder
/// and the identity its handle's stat gave, for the one stream that reads
/// it later.
pub struct PastSide {
    rel: String,
    stat: FileStat,
    id: crate::file_identity::FileId,
    file: cap_std::fs::File,
    folder: cap_std::fs::Dir,
    leaf: std::ffi::OsString,
}

impl std::fmt::Debug for PastSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PastSide")
            .field("rel", &self.rel)
            .field("stat", &self.stat)
            .finish_non_exhaustive()
    }
}

impl PastSide {
    /// The stat of the handle, the one the look took.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// A judgment of the file the look opened, as
    /// [`ReadSide::judgment`] takes one.
    pub fn judgment(&self) -> Result<FileJudgment> {
        judgment_of(self.file(), self.id(), &self.rel)
    }

    /// Whether the name still holds the file opened, unwritten, as
    /// [`ReadSide::still_named`] answers it.
    pub fn still_named(&self) -> Result<bool> {
        still_named_at(&self.folder, &self.leaf, self.id(), &self.rel)
    }

    /// The path the look was asked for.
    pub(crate) fn rel(&self) -> &str {
        &self.rel
    }

    /// The handle the look opened, standing at the file's start: the file
    /// the look saw whatever holds its name now, read by no one yet.
    pub(crate) fn file(&self) -> &cap_std::fs::File {
        &self.file
    }

    /// The identity read from the handle when the look opened it.
    pub(crate) fn id(&self) -> crate::file_identity::FileId {
        self.id
    }
}

/// A judgment of the file `file` holds, `id` being the identity a look at
/// `rel` read from that handle: a clone of the handle is kept and no name
/// is opened.
fn judgment_of(
    file: &cap_std::fs::File,
    id: crate::file_identity::FileId,
    rel: &str,
) -> Result<FileJudgment> {
    let held = file.try_clone().map_err(|error| {
        ChanError::io_with_context(error, format!("keep the handle that looked at {rel}"))
    })?;
    Ok(FileJudgment::of_handle(held.into_std(), id))
}

/// Whether `leaf` in `folder` holds the file `id` names, unwritten, by one
/// look at the name that reads no byte ([`crate::file_identity::file_at`]):
/// all four of node, length, modification time and change time must be
/// `id`'s. Nothing or anything else at the name is false.
fn still_named_at(
    folder: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
    id: crate::file_identity::FileId,
    rel: &str,
) -> Result<bool> {
    match crate::file_identity::file_at(folder, leaf) {
        Ok(now) => Ok(now == Some(id)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(ChanError::io_with_context(error, format!("look at {rel}"))),
    }
}

/// What a path holds by its metadata alone ([`DiskSide::reclassify`]).
#[derive(Debug)]
pub enum Reclassified {
    /// A regular file, whatever its name, size or bytes.
    File,
    /// Anything else, or a look at the name that failed: the error the
    /// editable-text read with its stat gives the path, which it reaches
    /// without reading a byte.
    Refused(ChanError),
}

/// What a look at a judged file found
/// ([`crate::Workspace::judged_look`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JudgedLook {
    /// The path no longer names the judged file unwritten: another file
    /// has the name, the judged file has another length or modification
    /// time, nothing or something that is not a regular file is there, or
    /// the file changed while it was read.
    Moved,
    /// The path names the judged file, unwritten, read whole through one
    /// handle while it stayed so.
    Live {
        /// The stat of the handle the bytes were read through.
        stat: FileStat,
        /// The SHA-256 of the file's raw bytes, as read.
        sha256: [u8; 32],
    },
}

/// What a judged read found ([`RootedFs::judged_read`]): a
/// [`JudgedLook`] with the bytes in place of their digest.
pub(crate) enum JudgedRead {
    /// As [`JudgedLook::Moved`].
    Moved,
    /// The judged file, unwritten, read whole through one handle while it
    /// stayed so: that handle's stat and the file's raw bytes.
    Live { stat: FileStat, bytes: Vec<u8> },
}

/// What the name of a path holds for a judgment ([`RootedFs::judge_name`]).
pub(crate) enum Judged {
    /// The regular file at the name, judged.
    File(FileJudgment),
    /// No entry at the name, or a folder on the way gone: the look's error.
    Absent(std::io::Error),
    /// A folder at the name.
    Folder,
    /// A symlink or another special file at the name, by the name
    /// [`fs_ops::describe_file_kind`] gives its kind.
    Special(&'static str),
}

/// A regular file a look read whole through one handle, between two stats of
/// that handle that agree in length, modification time and change time. It
/// keeps that handle and the handle of the file's folder, for
/// [`sync_as_read`](Self::sync_as_read), and the identity it took, for
/// [`still_named`](Self::still_named).
pub struct LookedFile {
    rel: String,
    bytes: Vec<u8>,
    sha256: [u8; 32],
    stat: FileStat,
    file: cap_std::fs::File,
    folder: cap_std::fs::Dir,
    leaf: std::ffi::OsString,
    /// The file's identity at the first stat: inode (on Windows the NTFS
    /// file id), length, modification and change time.
    id: crate::file_identity::FileId,
    /// The root handle the look resolved its path through.
    #[cfg(unix)]
    root: Arc<cap_std::fs::Dir>,
    /// The path the workspace's root is registered at.
    #[cfg(unix)]
    root_path: std::path::PathBuf,
    /// Each directory from the root to the file's folder, as a walk that
    /// follows no link met them at the look, nearest the root first
    /// ([`way_to`]); `None` where that walk did not end at the folder the
    /// look read in, as where a link is on the way.
    #[cfg(unix)]
    way: Option<Vec<crate::file_identity::NodeId>>,
    top: fs_ops::ClimbTop,
}

impl std::fmt::Debug for LookedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LookedFile")
            .field("rel", &self.rel)
            .field("len", &self.bytes.len())
            .field("stat", &self.stat)
            .finish_non_exhaustive()
    }
}

impl LookedFile {
    /// The number of the same open file whose bytes the look returned.
    /// An unavailable number cannot establish continuity after a rename.
    pub fn number(&self) -> Option<FileNumber> {
        FileNumber::of_handle(&self.file).ok()
    }

    /// The file's bytes as read, unchanged: no UTF-8 check, no line-end
    /// change. Their length is the stat's size.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The SHA-256 of [`bytes`](Self::bytes).
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// The stat of the handle the bytes were read through, as both of the
    /// look's stats agreed it.
    pub fn stat(&self) -> &FileStat {
        &self.stat
    }

    /// Prove that what was read is on stable storage under its path, in
    /// this order: the file is synced through the handle it was read
    /// through (the name is never opened again); then the file's folder,
    /// and each directory above it up to and with the root, found by a climb
    /// through `..` from that folder and synced nearest first, a climb that
    /// does not meet the root failing; then, after the last sync, a second
    /// climb from the same folder must meet, by identity, the directories
    /// synced, as many and in the same order, so a directory above the folder
    /// replaced while the climb was synced by one that now holds the folder,
    /// whose entries were never synced, fails; then the handle's
    /// identity must still be the one the read took (the inode, the length,
    /// and the modification and change times, so no write that moved one of
    /// them reached the file since); then the look's own path is resolved
    /// again from the workspace's root exactly as the look resolved it,
    /// through the same
    /// root handle and following a link inside the root where the look's
    /// open followed one, and the folder it reaches must be the folder the
    /// look read in, the name in it must hold the file that was read, and
    /// the path the root is registered at must still lead to that root.
    /// Where the look met no link on its path, each directory on the way,
    /// looked at by its name, must also be the one the look met. Any
    /// failure is the error, and the caller takes no change.
    ///
    /// For a file the look reached through a link inside the root, the
    /// climb goes through the real parents of the folder that holds the
    /// file, the directories whose entries name it, so those are synced;
    /// the directory holding the link's own entry is synced only where it is
    /// also one of them, and the resolution proves that the path still leads
    /// to the folder, not that the link's entry is on stable storage.
    ///
    /// Off Unix this does nothing and answers `Ok(())`: no sync of a file
    /// opened for reading is made there and no directory sync exists, so it
    /// proves nothing.
    pub fn sync_as_read(&self) -> Result<()> {
        #[cfg(unix)]
        {
            #[cfg(any(test, feature = "test-hooks"))]
            fs_ops::durability_hooks::sync_file(&self.file)
                .map_err(|error| ChanError::io_with_context(error, "fsync file"))?;
            self.file
                .sync_all()
                .map_err(|error| ChanError::io_with_context(error, "fsync file"))?;
            fs_ops::sync_dir_observed(&self.folder)?;
            let rel = std::path::Path::new(&self.rel);
            let synced = fs_ops::sync_climb_to(&self.folder, self.top, rel)?;
            fs_ops::climb_still_meets(&self.folder, self.top, &synced, rel)?;
            let now = self
                .file
                .metadata()
                .map_err(|error| ChanError::io_with_context(error, "stat the file read"))?;
            if crate::file_identity::FileId::from_metadata(&now) != Some(self.id) {
                return Err(ChanError::Io(format!(
                    "{} was written since it was read",
                    self.rel
                )));
            }
            self.still_on_its_path()
        }
        #[cfg(not(unix))]
        {
            let _ = (&self.file, &self.folder, &self.leaf, self.top);
            Ok(())
        }
    }

    /// Whether the name, in the folder the look opened, still holds the
    /// file read, unwritten: one look at the name that reads no byte, whose
    /// identity must be the one the look took at its first stat, in node,
    /// length, modification time and change time, on every platform (on
    /// Windows the NTFS file id and change time). Nothing or anything else
    /// at the name is false; a look that fails otherwise is the error.
    /// Unlike [`sync_as_read`](Self::sync_as_read) it syncs nothing and
    /// resolves no path from the root.
    pub fn still_named(&self) -> Result<bool> {
        still_named_at(&self.folder, &self.leaf, self.id, &self.rel)
    }

    /// Whether the look's path, resolved again from the workspace's root as
    /// the look resolved it, names the file that was read: the path the
    /// root is registered at, looked at as opening the workspace looks at
    /// it (links before its last component followed, a link at its last
    /// refused), holds the root the look went through (its device and
    /// inode); the path's folder, opened from the look's root handle as the
    /// look opened it, is the folder the look read in; where the look's own
    /// walk met no link, each directory on the way, looked at by its name
    /// and passed through ([`folders_on_the_way`]), is the one that walk
    /// met; and the name in the folder holds the file's inode.
    ///
    /// The directories in between are compared only where the look met no
    /// link: there they also refuse a directory on the way replaced by
    /// another into which the folder read was moved whole, which the climb
    /// may not have synced, though the path leads to the same folder.
    #[cfg(unix)]
    fn still_on_its_path(&self) -> Result<()> {
        use crate::file_identity::dir_node;
        use std::os::unix::fs::MetadataExt as _;
        let moved = |what: &str| {
            ChanError::Io(format!(
                "{} no longer names the file that was read: {what}",
                self.rel
            ))
        };
        let looked = |error: std::io::Error| {
            ChanError::io_with_context(error, format!("look at the path of {}", self.rel))
        };
        let root = std::fs::symlink_metadata(&self.root_path).map_err(looked)?;
        if !root.is_dir() || (root.dev(), root.ino()) != (self.top.dev, self.top.ino) {
            return Err(moved("the workspace's root is another directory"));
        }
        let rel_path = fs_ops::validate_rel(&self.rel)?;
        let folder = match rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => self.root.open_dir(parent),
            None => self.root.try_clone(),
        };
        let folder = match folder {
            Ok(folder) => folder,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(moved("its path no longer leads to a folder"))
            }
            Err(error) => return Err(looked(error)),
        };
        if dir_node(&folder).map_err(looked)? != dir_node(&self.folder).map_err(looked)? {
            return Err(moved("its path leads to another folder"));
        }
        if let Some(way) = &self.way {
            match folders_on_the_way(&self.root, &rel_path).map_err(looked)? {
                Some((now, _)) if now == *way => {}
                _ => return Err(moved("a folder on its path is another directory")),
            }
        }
        let named = match crate::file_identity::file_at(&folder, &self.leaf) {
            Ok(named) => named,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(looked(error)),
        };
        if named.map(|named| named.node()) != Some(self.id.node()) {
            return Err(moved("its name holds another file"));
        }
        Ok(())
    }
}

impl LookedFile {
    /// The whole number of the file read, from the handle it was read
    /// through. It is called inside a [`RootedFs::number_at`] scope of the
    /// file's path, as every read of a number under a root is.
    pub(crate) fn file_number(&self) -> std::io::Result<FileNumber> {
        FileNumber::of_handle(&self.file)
    }

    /// The read alone, with `number`, the file's whole number, and `root`,
    /// the root it was read under, for an observation to answer: the bytes,
    /// their digest, the stat, the identity and the handle they were read
    /// through. The handle of the file's folder is dropped here, and so is
    /// all the look kept of the way to it.
    pub(crate) fn into_read(self, number: FileNumber, root: ObservedRoot) -> ObservedRead {
        let LookedFile {
            bytes,
            sha256,
            stat,
            file,
            id,
            ..
        } = self;
        ObservedRead {
            number,
            bytes,
            sha256,
            stat,
            id,
            file,
            root,
        }
    }
}

/// What a look's caller found before the file's folder was opened, which the
/// look keeps with the file: on Unix the root handle the folder was reached
/// from, and the directories a walk that follows no link met on the way
/// there, or `None` where no such walk was made or it did not end at that
/// folder. Off Unix a look keeps neither.
struct LookAt {
    #[cfg(unix)]
    root: Arc<cap_std::fs::Dir>,
    #[cfg(unix)]
    way: Option<Vec<crate::file_identity::NodeId>>,
}

/// A regular file an observation read ([`Observation::Read`]): the file's
/// whole number, its bytes with their SHA-256, the stat and the identity
/// the read took from its handle before the first byte, that handle, and
/// the root the file was read under. It holds no directory handle.
pub(crate) struct ObservedRead {
    pub(crate) number: FileNumber,
    pub(crate) bytes: Vec<u8>,
    pub(crate) sha256: [u8; 32],
    pub(crate) stat: FileStat,
    pub(crate) id: crate::file_identity::FileId,
    pub(crate) file: cap_std::fs::File,
    pub(crate) root: ObservedRoot,
}

impl ObservedRead {
    /// Recover the folder for a durability barrier. The observation releases
    /// its directory handles before returning, so that even Windows callers
    /// can rename a directory while holding the observation.
    pub(crate) fn into_looked(self, fs: &RootedFs, rel: String) -> Result<LookedFile> {
        let path = fs_ops::validate_rel(&rel)?;
        let leaf = path.file_name().ok_or(ChanError::PathEmpty)?.to_os_string();
        fs.root_stands()?;
        let (root, number) = fs.root_held();
        if number != Some(self.root.number) {
            return Err(copy_changed());
        }
        let (folder, _) = fs
            .open_folder_exact(crate::move_private::folder_of(&rel))
            .map_err(|error| map_cap_err(error, &path))?
            .ok_or_else(copy_changed)?;
        // The volume may resolve a different spelling to the same node.
        // Require the stored names as well as the file we actually read.
        match fs.observe_entry(&rel, false) {
            EntryObservation::Found(number) if number == self.number => {}
            EntryObservation::Unobserved(error) => return Err(error),
            _ => return Err(copy_changed()),
        }
        if !Arc::ptr_eq(&root, &fs.dir()) || !still_named_at(&folder, &leaf, self.id, &rel)? {
            return Err(copy_changed());
        }
        #[cfg(unix)]
        let way = way_to(&root, &path, &folder).ok_or_else(copy_changed)?;
        Ok(LookedFile {
            rel,
            bytes: self.bytes,
            sha256: self.sha256,
            stat: self.stat,
            file: self.file,
            id: self.id,
            #[cfg(unix)]
            way: Some(way),
            #[cfg(unix)]
            root,
            #[cfg(unix)]
            root_path: fs.root_path.clone(),
            folder,
            leaf,
            top: fs.climb_top(),
        })
    }
}

/// The root an observation walked from, as it took it before its first
/// walk: the root directory's whole number, kept from the open of the very
/// handle the observation walked from, and the read of that handle's
/// volume.
pub(crate) struct ObservedRoot {
    pub(crate) number: FileNumber,
    pub(crate) domain: RawDomain,
}

/// What an observation of one file's path found
/// ([`RootedFs::observe_named`]).
pub(crate) enum Observation {
    /// The path named one regular file in the root's volume, by its exact
    /// spelling and through no link, from before it was read until after.
    Read(Box<ObservedRead>),
    /// The observation was made, and the path names no such file.
    Unproved(Unproved),
    /// No observation was made, with the error that says why.
    Unobserved(Unobserved, ChanError),
}

/// What an observation of one entry's path found, the entry not read
/// ([`RootedFs::observe_entry`]).
pub(crate) enum EntryObservation {
    /// The path named one entry of the kind asked, in the root's volume, by
    /// its exact spelling and through no link, from the first look until
    /// after the last: the entry's whole number.
    Found(FileNumber),
    /// The observation was made, and the path names no such entry.
    Unproved(Unproved),
    /// No observation was made, with the error that says why: a step
    /// failed, two looks at one name disagreed, or the tree changed while
    /// it was observed.
    Unobserved(ChanError),
}

/// What a look at one private name of a move found
/// ([`RootedFs::look_private`]).
#[derive(Debug)]
pub(crate) enum PrivateLook {
    /// The name holds nothing in the folder at its path, whose whole
    /// number is `parent`.
    Absent { parent: FileNumber },
    /// The name holds an entry, whatever it is, in the folder at its path,
    /// whose whole number is `parent`: `number` is the entry's whole
    /// number, read as every number under the root is
    /// ([`RootedFs::number_at`]), and `kind` its kind.
    Occupied {
        parent: FileNumber,
        number: FileNumber,
        kind: EntryKind3,
    },
    /// The walk to the folder at the name's path found none
    /// ([`RootedFs::open_folder_exact`] answered `None`): a name on the way
    /// holds nothing, a link or anything but a directory, or a folder on
    /// the way was replaced while it was walked. The walk answers these
    /// three alike. The name itself was not looked at, so this is no
    /// absence of it.
    NoParent,
    /// No look was made, with the error that says why.
    Unobserved(ChanError),
}

/// Why an observation that was made vouches for no file at its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unproved {
    /// A folder on the way, or the file's own name, resolves but is
    /// listed by its folder only in another case.
    Spelling,
    /// A name on the way holds something that is not a folder, or the last
    /// name something that is not a regular file: a link, a special file,
    /// a folder.
    Kind,
    /// A folder on the way, or the file itself, lies outside the volume of
    /// the workspace root: behind another mount, or in another subvolume.
    Domain,
    /// The file read is not the one a vouched image is of: another entry
    /// has the name, or the image was recorded under another root.
    Identity,
    /// The file read is the one a vouched image is of, and holds another
    /// length or other bytes.
    Bytes,
    /// A folder on the way, or the file's name, is not there.
    Absent,
    /// A regular file is there that a look does not read: it is longer
    /// than a look's bound, or it is not text.
    CannotBeRead,
}

/// Why no observation was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unobserved {
    /// A step failed, or two looks at one name disagreed before the file
    /// was read: the root did not answer its check, a folder could not be
    /// opened or listed, a volume or a number could not be read, the file
    /// could not be opened or read. Nothing is known of the path.
    Fault,
    /// The tree changed while it was observed: after the file was read, a
    /// folder on the way or the file's name held another entry, another
    /// spelling or nothing, or led through a mount outside the root's
    /// volume, or the root's volume answered differently, or the workspace
    /// root's path held another directory. For a first proof this is no
    /// observation; for a last look at a file already proved it is a
    /// difference.
    Changed,
}

/// What a look says of a file that holds `size` bytes, more than its bound:
/// the words of that refusal, by which an observation tells it from a step
/// that failed.
fn past_the_look_bound(rel: &str, size: u64) -> String {
    let bound = crate::workspace::RECOVERY_RECORD_LIMIT;
    format!("{rel} holds {size} bytes, over the {bound} a look reads")
}

/// How a folder lists one name ([`RootedFs::listed`]).
enum Listing {
    /// An entry is the name byte for byte.
    Exact,
    /// No entry is the name, and one is the name in another case.
    Respelled,
    /// No entry is the name in any case.
    Missing,
}

/// Why one walk of an observation did not prove the way to its file
/// ([`RootedFs::walk_proved`]).
enum WalkEnd {
    /// What the walk found, as an observation answers it.
    Unproved(Unproved),
    /// Two looks at one name disagreed, and how.
    Differs(&'static str),
    /// A step failed, with what it was doing.
    Failed(&'static str, std::io::Error),
}

/// The directories from `root` to the folder `rel_path` names, as
/// [`folders_on_the_way`] meets them, when that walk ends at `folder`, the
/// folder a look opened: `None` otherwise, as where a link is on the way.
#[cfg(unix)]
fn way_to(
    root: &cap_std::fs::Dir,
    rel_path: &std::path::Path,
    folder: &cap_std::fs::Dir,
) -> Option<Vec<crate::file_identity::NodeId>> {
    use crate::file_identity::dir_node;
    let (way, last) = folders_on_the_way(root, rel_path).ok()??;
    (dir_node(&last).ok()? == dir_node(folder).ok()?).then_some(way)
}

/// Walk from `root` through each folder of `rel_path`'s parent, each looked
/// at by its name without following a link and passed through as the
/// directory that look saw ([`crate::file_identity::pass_dir_at`]): their
/// identities, nearest the root first, and the last one's handle, a clone of
/// `root` for a file at the root. `Ok(None)` where a name on the way holds
/// nothing, or anything but a directory, a link included, or another
/// directory by the time it is passed through.
#[cfg(unix)]
fn folders_on_the_way(
    root: &cap_std::fs::Dir,
    rel_path: &std::path::Path,
) -> std::io::Result<Option<(Vec<crate::file_identity::NodeId>, cap_std::fs::Dir)>> {
    use crate::file_identity::{dir_at, pass_dir_at};
    let mut way = Vec::new();
    let mut at = root.try_clone()?;
    for folder in rel_path
        .parent()
        .into_iter()
        .flat_map(std::path::Path::components)
    {
        let name = folder.as_os_str();
        let node = match dir_at(&at, name) {
            Ok(Some(node)) => node,
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(next) = pass_dir_at(&at, name, node)? else {
            return Ok(None);
        };
        way.push(node);
        at = next;
    }
    Ok(Some((way, at)))
}

/// Which of a look's two stats of its handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LookStat {
    /// Before the bytes are read.
    First,
    /// After the bytes are read.
    Second,
}

/// A look's answer for a root that did not answer its check: no look where
/// the mount is unreachable, cannot be read where the root is gone or
/// replaced.
fn root_unanswered(error: ChanError) -> Look {
    match error {
        ChanError::RootUnavailable { .. } => Look::NoLook(error),
        error => Look::CannotBeRead { error, stat: None },
    }
}

/// A side's answer for a root that did not answer its check, as a look's
/// ([`root_unanswered`]): no look where the mount is unreachable, refused
/// with the root's error where the root is gone or replaced.
fn side_root_unanswered(error: ChanError) -> DiskSide {
    match error {
        ChanError::RootUnavailable { .. } => DiskSide::NoLook(error),
        error => DiskSide::Refused { error, stat: None },
    }
}

/// A side's answer for a stat of its handle, or its identity, that failed
/// with `error`: no look where the mount does not answer
/// ([`is_transport_error`]), inaccessible otherwise.
fn side_stat_failed(error: std::io::Error, rel_path: &std::path::Path, stat: FileStat) -> DiskSide {
    if is_transport_error(&error) {
        return DiskSide::NoLook(map_cap_err(error, rel_path));
    }
    DiskSide::Inaccessible {
        error: map_cap_err(error, rel_path),
        stat,
    }
}

/// A side's answer for a file whose identity moved while it was looked at:
/// no look, so no answer holds bytes of two files.
fn changed_while_looked_at(rel: &str) -> DiskSide {
    DiskSide::NoLook(ChanError::Io(format!(
        "{rel} changed while it was looked at; look again once it is quiet"
    )))
}

/// A side refused before any byte of it was read, with the error the
/// editable-text read gives it ([`refused_as_text`]).
fn refused_side(rel: &str, error: ChanError, stat: Option<FileStat>) -> DiskSide {
    DiskSide::Refused {
        error: refused_as_text(rel, error),
        stat,
    }
}

/// The error the editable-text read with its stat
/// ([`RootedFs::read_text_with_stat`]) gives `rel` where, past its gate, it
/// fails with `error` before reading a byte: a name the extension
/// classifier types as text passes the gate and meets `error`; any other
/// fails the gate first, as `NotEditableText`, since its sniff
/// ([`RootedFs::sniff_is_text`]) reads nothing of that entry either.
fn refused_as_text(rel: &str, error: ChanError) -> ChanError {
    if fs_ops::is_editable_text(rel) {
        error
    } else {
        ChanError::NotEditableText(rel.to_string())
    }
}

/// The error the editable-text read with its stat gives a file it reads
/// whole as `bytes`, none where it reads them as text: at a name the
/// extension classifier types as nothing, `NotEditableText` where the first
/// [`fs_ops::TEXT_SNIFF_BYTES`] do not sniff as text, as its gate's sniff
/// reads them; then the failure its text read meets in bytes that are not
/// UTF-8, taken from the same read over the bytes in memory.
pub(crate) fn text_read_words(rel: &str, bytes: &[u8]) -> Option<ChanError> {
    let sniffed = &bytes[..bytes.len().min(fs_ops::TEXT_SNIFF_BYTES)];
    if !fs_ops::is_editable_text(rel) && !fs_ops::looks_like_text(sniffed) {
        return Some(ChanError::NotEditableText(rel.to_string()));
    }
    if std::str::from_utf8(bytes).is_ok() {
        return None;
    }
    std::io::Read::read_to_string(&mut &bytes[..], &mut String::new())
        .err()
        .map(ChanError::from)
}

/// A look's answer for a stat that failed with `error`: no look where the
/// mount does not answer ([`is_transport_error`]), cannot be read otherwise.
fn stat_failed(error: std::io::Error, rel_path: &std::path::Path, stat: Option<FileStat>) -> Look {
    if is_transport_error(&error) {
        return Look::NoLook(map_cap_err(error, rel_path));
    }
    Look::CannotBeRead {
        error: map_cap_err(error, rel_path),
        stat,
    }
}

/// A look distinguishes a directory at the path from a special file.
fn look_regular_file(
    meta: &cap_std::fs::Metadata,
    rel: &str,
    rel_path: &std::path::Path,
) -> Result<()> {
    if meta.is_dir() {
        return Err(ChanError::Io(format!("not a file: {rel}")));
    }
    regular_file(meta, rel_path)
}

fn regular_file(meta: &cap_std::fs::Metadata, rel_path: &std::path::Path) -> Result<()> {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ChanError::SpecialFile {
                kind: "reparse point".into(),
                path: rel_path.to_path_buf(),
            });
        }
    }
    let file_type = meta.file_type();
    if file_type.is_file() && !file_type.is_symlink() {
        return Ok(());
    }
    Err(ChanError::SpecialFile {
        kind: describe_cap_file_kind(&file_type).to_string(),
        path: rel_path.to_path_buf(),
    })
}

/// Open `leaf` in `folder` to read it, without following a final symlink
/// and without blocking on a FIFO put there since it was looked at. On
/// Windows open a reparse point itself so the handle check can refuse it.
fn open_to_look(
    folder: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
) -> std::io::Result<cap_std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags};
        let fd = openat(
            folder,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(cap_std::fs::File::from_std(std::fs::File::from(fd)))
    }
    #[cfg(not(unix))]
    {
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use cap_std::fs::OpenOptionsExt as _;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        folder.open_with(leaf, &options)
    }
}

/// The cap a bounded text page needs: at a nonzero offset its window holds
/// up to three bytes before the offset, so an offset inside a character can
/// name that character's first byte, and at least one character of up to
/// four bytes after it.
fn bounded_page_fits(max_bytes: usize, offset: u64) -> Result<()> {
    if offset > 0 && max_bytes < 7 {
        return Err(ChanError::Io(
            "bounded text page needs at least seven bytes at a nonzero offset".to_string(),
        ));
    }
    Ok(())
}

/// One bounded UTF-8 page of a file of `size` bytes from the byte `offset`
/// ([`RootedFs::read_text_with_stat_bounded_from`]): empty at or past the
/// end; otherwise `read` answers the window's bytes from its start, at most
/// its length, the window starting up to three bytes before `offset` and
/// holding at most `max_bytes`. The window ends at `size`, the stat of the
/// handle read, so bytes the file gains after that stat are not read. An
/// offset inside a character is an error naming that character's first
/// byte. A cut inside a character ends the page at that character's first
/// byte, and only the bytes read are validated, with the error
/// `read_text_with_stat` gives.
fn bounded_page(
    size: u64,
    max_bytes: usize,
    offset: u64,
    read: impl FnOnce(u64, u64) -> std::io::Result<Vec<u8>>,
) -> Result<String> {
    use std::io::Read;
    if offset >= size {
        return Ok(String::new());
    }
    let start = offset.saturating_sub(3);
    let limit = (size - start).min(max_bytes as u64);
    let mut bytes = read(start, limit)?;
    let prefix_len = (offset - start) as usize;
    if bytes.len() <= prefix_len {
        return Ok(String::new());
    }
    if offset > 0 && bytes[prefix_len] & 0xc0 == 0x80 {
        let mut first = prefix_len;
        while first > 0 && bytes[first] & 0xc0 == 0x80 {
            first -= 1;
        }
        return Err(ChanError::Io(format!(
            "offset {offset} falls inside a UTF-8 character starting at byte {}",
            start + first as u64
        )));
    }
    let cut = start + limit < size && bytes.len() as u64 == limit;
    if cut {
        if let Err(error) = std::str::from_utf8(&bytes[prefix_len..]) {
            // Only a character the cut splits ends the bytes early; an
            // invalid byte before it is left for the check below.
            if error.error_len().is_none() {
                bytes.truncate(prefix_len + error.valid_up_to());
            }
        }
    }
    // Validated as `read_text_with_stat` validates, with its error.
    let mut text = String::with_capacity(bytes.len() - prefix_len);
    (&bytes[prefix_len..]).read_to_string(&mut text)?;
    Ok(text)
}

/// At most `limit` bytes of `file` from `start`, read by reads that name
/// their offset and stop early only at the end of the file.
fn read_window_at(file: &cap_std::fs::File, start: u64, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; limit as usize];
    let mut filled = 0;
    while filled < bytes.len() {
        match fs_ops::read_at(file, &mut bytes[filled..], start + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(filled);
    Ok(bytes)
}

/// A write's budget and UTF-8 rule.
struct WritePolicy {
    limit: u64,
    validate_utf8: bool,
    /// Bytes bound for an editable text name: invalid UTF-8 among them is
    /// refused as such.
    bytes_target_is_text: bool,
}

/// The refusal for non-UTF-8 bytes bound for the editable text file `rel`.
fn non_utf8_editable_text(rel: &str) -> ChanError {
    ChanError::NonUtf8EditableText(format!(
        "refusing to write non-UTF-8 bytes to editable text file: {rel}"
    ))
}

fn emit_valid_utf8_chunks<F>(rel: &str, pending: &mut Vec<u8>, on_event: &mut F) -> Result<bool>
where
    F: FnMut(TextReadEvent<'_>) -> bool,
{
    if pending.is_empty() {
        return Ok(true);
    }
    match std::str::from_utf8(pending) {
        Ok(s) => {
            let keep_going = s.is_empty() || on_event(TextReadEvent::Chunk(s));
            pending.clear();
            Ok(keep_going)
        }
        Err(e) => {
            if e.error_len().is_some() {
                return Err(ChanError::Io(format!(
                    "invalid UTF-8 in editable text file: {rel}"
                )));
            }
            let valid_up_to = e.valid_up_to();
            if valid_up_to > 0 {
                let keep_going = {
                    let valid = std::str::from_utf8(&pending[..valid_up_to]).map_err(|e| {
                        ChanError::Io(format!("invalid UTF-8 in editable text file: {rel}: {e}"))
                    })?;
                    on_event(TextReadEvent::Chunk(valid))
                };
                if !keep_going {
                    return Ok(false);
                }
                pending.drain(..valid_up_to);
            }
            if pending.len() > 4 {
                return Err(ChanError::Io(format!(
                    "invalid UTF-8 in editable text file: {rel}"
                )));
            }
            Ok(true)
        }
    }
}

/// cap-std variant of `mtime_secs` for `cap_std::fs::Metadata`.
fn mtime_secs_cap(meta: &cap_std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .map(|t| t.into_std())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

/// cap-std variant of `mtime_ns` for `cap_std::fs::Metadata`.
fn mtime_ns_cap(meta: &cap_std::fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .map(|t| t.into_std())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
}

/// The change time of an open file, `meta` being its handle's stat: the
/// inode's `ctime` with its nanoseconds on Unix, the handle's `ChangeTime`
/// on Windows, whose query failing is the error. The system sets it from the
/// file system's clock on every change to the file's data or attributes, a
/// modification time set back included, so it does not move over a change
/// within the same tick of that clock as the change before; on Unix no call
/// sets it back. Compared only for
/// equality. `Ok(None)` where the platform reports none. On Windows it is
/// what the handle answers when this is called, not what `meta` holds, so a
/// caller that compares two change times around a read takes the first
/// before the read.
fn change_time_queried(
    file: &cap_std::fs::File,
    meta: &cap_std::fs::Metadata,
) -> std::io::Result<Option<(i64, i64)>> {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let _ = file;
        Ok(Some((meta.ctime(), meta.ctime_nsec())))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        windows_change_time(file).map(|ticks| Some((ticks, 0)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        Ok(None)
    }
}

/// Whether an open file still has a name, `meta` being its handle's stat:
/// on Unix a link count above zero; on Windows a file not marked for
/// deletion whose standard information counts a link. A file this cannot
/// tell about counts as linked.
fn still_linked(file: &cap_std::fs::File, meta: &cap_std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let _ = file;
        meta.nlink() > 0
    }
    #[cfg(windows)]
    {
        let _ = meta;
        windows_still_linked(file).unwrap_or(true)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        true
    }
}

/// Whether an open file is neither marked for deletion nor without links,
/// from its standard information.
#[cfg(windows)]
fn windows_still_linked(file: &cap_std::fs::File) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };

    // SAFETY: an all-zero `FILE_STANDARD_INFO` is a valid value of the
    // plain-data struct the call fills.
    let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `file`, and `info` is
    // writable for the size passed.
    let filled = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if filled == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.DeletePending == 0 && info.NumberOfLinks > 0)
}

/// The `ChangeTime` of an open file's basic information, in 100 ns ticks.
#[cfg(windows)]
fn windows_change_time(file: &cap_std::fs::File) -> std::io::Result<i64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };

    // SAFETY: an all-zero `FILE_BASIC_INFO` is a valid value of the
    // plain-data struct the call fills.
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `file`, and `info` is
    // writable for the size passed.
    let filled = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if filled == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.ChangeTime)
}

/// A test's fault in the listings of one directory: while its guard lives,
/// every entry a one-level listing of that directory reads is an entry
/// error, or has a type that cannot be read, the shapes a filesystem that
/// fails one entry gives, and every entry a counted subtree walk
/// (`fs_ops::list_tree_prefix_counted`) meets in that directory is a walk
/// error, or has metadata that cannot be read. Keyed by the directory as
/// the core's root path and the listed path spell it.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod list_entry_faults {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// How the entries of a faulted directory fail.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Fault {
        /// The entry itself is an error.
        Entry,
        /// The entry reads, its type (in a walk, its metadata) does not.
        Type,
    }

    static FAILING: LazyLock<Mutex<HashMap<PathBuf, Fault>>> = LazyLock::new(Default::default);

    /// Removes its fault when dropped.
    pub struct EntryFault(PathBuf);

    impl Drop for EntryFault {
        fn drop(&mut self) {
            FAILING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Fail every entry the listings of `dir` read, as `fault` says, until
    /// the guard drops.
    pub fn fail(dir: &Path, fault: Fault) -> EntryFault {
        FAILING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(dir.to_path_buf(), fault);
        EntryFault(dir.to_path_buf())
    }

    /// Fail every entry the listings of `dir` read until the guard drops.
    pub fn fail_entries_of(dir: &Path) -> EntryFault {
        fail(dir, Fault::Entry)
    }

    pub(crate) fn failing(dir: &Path) -> Option<Fault> {
        FAILING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(dir)
            .copied()
    }
}

/// A test's step at the publish point of a write: once a staged or streamed
/// write's body is synced, just before its last looks at the root and at the
/// folder its path names, which come just before a judged replace looks at
/// its target for the last time and before a create or a replace renames
/// its temporary onto the name; just before an exclusive directory create
/// makes its leaf; and just before an empty text create looks at its root
/// and claims its name.
/// A test puts an entry at the path there, changes the file, or moves its
/// folder, to play a program that acts after every earlier look.
/// Distinct from [`crate::workspace::cas_write_hooks`], which runs inside a
/// compare-and-swap text write.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the target's path under the root
/// the write goes through ([`crate::Workspace::root`],
/// [`crate::MiniWorkspace::root`]), runs once, in the next such write of
/// that path, on the thread that makes the write, and the guard [`set`]
/// returns removes a hook no write ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod judged_publish_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no write ran it.
    pub struct HookGuard(PathBuf);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once at the publish point of the next staged or streamed
    /// write, or exclusive directory create, at `path`.
    pub fn set(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Box::new(hook));
        HookGuard(path.to_path_buf())
    }

    pub(crate) fn run(path: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A test's steps in a reported staged commit
/// ([`crate::Workspace::commit_staged`],
/// [`crate::Workspace::commit_staged_create_only`]) in its one look at the
/// name it published: right after the look opened the name and before it
/// reads the stat of that handle
/// ([`after_open`](written_look_hooks::after_open)), and right after the
/// look, before the commit answers
/// ([`after_look`](written_look_hooks::after_look)). A test acts there as
/// another program: between the open and the stat, where only a stat read
/// by name and not through the handle meets what it put at the name, and
/// between that look and its caller's later check of the written file
/// ([`crate::WrittenFile::holds`]).
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the target's path under the root
/// the commit goes through ([`crate::Workspace::root`]) and its step, runs
/// once, in the next such commit of that path, on the thread that makes the
/// commit, and the guard either function returns removes a hook no commit
/// ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod written_look_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Hook = Box<dyn FnOnce() + Send>;
    type Key = (PathBuf, Step);
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Where in the look a hook runs.
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Step {
        AfterOpen,
        AfterLook,
    }

    /// Removes its hook if no commit ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once in the look the next reported staged commit of `path`
    /// takes at its name, right after it opened the name and before it reads
    /// the stat of that handle.
    pub fn after_open(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        set((path.to_path_buf(), Step::AfterOpen), Box::new(hook))
    }

    /// Run `hook` once right after the look the next reported staged commit
    /// of `path` takes at its name.
    pub fn after_look(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        set((path.to_path_buf(), Step::AfterLook), Box::new(hook))
    }

    fn set(key: Key, hook: Hook) -> HookGuard {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), hook);
        HookGuard(key)
    }

    pub(crate) fn run_after_open(path: &Path) {
        take_and_run((path.to_path_buf(), Step::AfterOpen));
    }

    pub(crate) fn run(path: &Path) {
        take_and_run((path.to_path_buf(), Step::AfterLook));
    }

    fn take_and_run(key: Key) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A test's step just before one of a look's two stats of its handle
/// ([`crate::Workspace::look`], and the judged look,
/// [`crate::Workspace::judged_look`], which makes no change time query),
/// or the change time query that follows
/// either, or one of the chunked read's two change time queries: it acts as
/// another program there (writes the file between the stats), or answers an
/// error that becomes that stat's or that query's failure.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by the file's path under the root
/// the look goes through ([`crate::Workspace::root`]), the stat, and
/// whether it comes before the stat or its change time query; it runs once,
/// in the next look of that path, and the guard returned removes a hook no
/// look ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod look_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    use super::LookStat;

    type Hook = Box<dyn FnOnce() -> std::io::Result<()> + Send>;
    type Key = (PathBuf, LookStat, Query);
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// What a hook comes before: the stat itself, the change time query
    /// that follows it, or the chunked read's change time query after its
    /// first or second stat.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    enum Query {
        Stat,
        ChangeTime,
        ChunkedReadChangeTime,
    }

    /// Removes its hook if no look ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    fn set(
        path: &Path,
        at: LookStat,
        query: Query,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        let key = (path.to_path_buf(), at, query);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    /// Run `hook` just before the first stat, which comes before the bytes
    /// are read, of the next look at `path`.
    pub fn before_first_stat(
        path: &Path,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        set(path, LookStat::First, Query::Stat, hook)
    }

    /// Run `hook` just before the second stat, which comes after every byte
    /// is read, of the next look at `path`.
    pub fn before_second_stat(
        path: &Path,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        set(path, LookStat::Second, Query::Stat, hook)
    }

    /// Run `hook` just before the change time query that follows the first
    /// stat of the next look at `path`; an error it answers is that query's
    /// failure.
    pub fn before_first_change_time(
        path: &Path,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        set(path, LookStat::First, Query::ChangeTime, hook)
    }

    /// Run `hook` just before the change time query that follows the second
    /// stat of the next look at `path`; an error it answers is that query's
    /// failure.
    pub fn before_second_change_time(
        path: &Path,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        set(path, LookStat::Second, Query::ChangeTime, hook)
    }

    /// Run `hook` just before the change time query that follows the stat
    /// the chunked read ([`crate::Workspace::read_text_with_stat_chunked`])
    /// takes before it reads, in its next read of `path`; an error it
    /// answers is that query's failure.
    pub fn before_chunked_read_first_change_time(
        path: &Path,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        set(path, LookStat::First, Query::ChunkedReadChangeTime, hook)
    }

    /// Run `hook` just before the change time query that follows the stat
    /// the chunked read takes once every byte is read, in its next read of
    /// `path`; an error it answers is that query's failure.
    pub fn before_chunked_read_second_change_time(
        path: &Path,
        hook: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> HookGuard {
        set(path, LookStat::Second, Query::ChunkedReadChangeTime, hook)
    }

    pub(crate) fn run(path: &Path, at: LookStat) -> std::io::Result<()> {
        take(path, at, Query::Stat)
    }

    pub(crate) fn run_chunked_read_change_time(path: &Path, at: LookStat) -> std::io::Result<()> {
        take(path, at, Query::ChunkedReadChangeTime)
    }

    pub(crate) fn run_change_time(path: &Path, at: LookStat) -> std::io::Result<()> {
        take(path, at, Query::ChangeTime)
    }

    fn take(path: &Path, at: LookStat, query: Query) -> std::io::Result<()> {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(path.to_path_buf(), at, query));
        match hook {
            Some(hook) => hook(),
            None => Ok(()),
        }
    }
}

/// A test's counts of what reads a file: the whole reads of the
/// editable-text read with its stat
/// ([`crate::Workspace::read_text_with_stat`]), the reads of the text
/// sniff ([`crate::Workspace::sniff_is_text`]), the opens of a side's look
/// ([`crate::Workspace::classify_side`]) and the bytes it read, and the
/// bytes the baseline comparison of a compare-and-swap text write
/// ([`crate::Workspace::write_text_if_unchanged`]) read. A test reads a
/// count before and after the one call it proves and compares the two. It
/// also holds a step inside that comparison ([`after_size_check`]), where
/// a test acts as another program once the file's size was compared.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`; other builds count nothing. A count is keyed by the
/// file's path under the root the read goes through
/// ([`crate::Workspace::root`]) and only grows.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod read_counts {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// What a count counts.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Count {
        /// A whole read by the editable-text read with its stat, counted
        /// once its handle is open and before its first byte.
        WholeRead,
        /// A read of the text sniff, counted once its handle is open and
        /// before its first byte.
        SniffRead,
        /// An open of the file by a side's look.
        SideOpen,
        /// The bytes a side's look read.
        SideBytes,
        /// The bytes the baseline comparison of a compare-and-swap text
        /// write read.
        BaselineBytes,
    }

    static COUNTS: LazyLock<Mutex<HashMap<(PathBuf, Count), u64>>> =
        LazyLock::new(Default::default);

    /// Add `by` to the count of `count` for `path`.
    pub(crate) fn add(path: &Path, count: Count, by: u64) {
        let mut counts = COUNTS.lock().unwrap_or_else(PoisonError::into_inner);
        let at = counts.entry((path.to_path_buf(), count)).or_default();
        *at = at.saturating_add(by);
    }

    fn get(path: &Path, count: Count) -> u64 {
        COUNTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(path.to_path_buf(), count))
            .copied()
            .unwrap_or(0)
    }

    /// How many whole reads of `path` the editable-text read with its stat
    /// began.
    pub fn whole_reads(path: &Path) -> u64 {
        get(path, Count::WholeRead)
    }

    /// How many reads of `path` the text sniff began.
    pub fn sniff_reads(path: &Path) -> u64 {
        get(path, Count::SniffRead)
    }

    /// How many times a side's look opened `path`. A side's reclassification
    /// ([`crate::DiskSide::reclassify`]) opens nothing.
    pub fn side_opens(path: &Path) -> u64 {
        get(path, Count::SideOpen)
    }

    /// How many bytes of `path` a side's look read.
    pub fn side_bytes(path: &Path) -> u64 {
        get(path, Count::SideBytes)
    }

    /// How many bytes of `path` the baseline comparison of a
    /// compare-and-swap text write read.
    pub fn baseline_bytes(path: &Path) -> u64 {
        get(path, Count::BaselineBytes)
    }

    type Hook = Box<dyn FnOnce() + Send>;
    static AFTER_SIZE_CHECK: LazyLock<Mutex<HashMap<PathBuf, Hook>>> =
        LazyLock::new(Default::default);

    /// Removes its hook if no comparison ran it.
    pub struct HookGuard(PathBuf);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            AFTER_SIZE_CHECK
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `hook` once in the next baseline comparison of the file at
    /// `path` that finds the file's size equal to the baseline's length,
    /// after that size comparison and before the file is opened, on the
    /// thread that makes the comparison.
    pub fn after_size_check(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        AFTER_SIZE_CHECK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), Box::new(hook));
        HookGuard(path.to_path_buf())
    }

    pub(crate) fn run_after_size_check(path: &Path) {
        let hook = AFTER_SIZE_CHECK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(path);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A test's step inside a staged copy
/// ([`crate::Workspace::stage_copy`],
/// [`crate::Workspace::publish_staged_copy`]), where it acts as another
/// program or holds the copy: while a source file is read, after a staged
/// file is written and before it is read back (so before the stage is
/// sealed), and after the publication took the destination's name and
/// before the folder that holds it is synced.
///
/// Compiled for this crate's tests and for downstream test builds that
/// enable `test-hooks`. A hook is keyed by a path under the root the copy
/// goes through ([`crate::Workspace::root`]) and its point, runs once, in
/// the next copy that meets both, on the thread that makes the copy, and
/// the guard returned removes a hook no copy ran.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod staged_copy_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    /// Where a hook runs.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Point {
        Reading,
        Readback,
        Named,
    }

    type Hook = Box<dyn FnOnce() + Send>;
    type Key = (PathBuf, Point);
    static HOOKS: LazyLock<Mutex<HashMap<Key, Hook>>> = LazyLock::new(Default::default);

    /// Removes its hook if no copy ran it.
    pub struct HookGuard(Key);

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    fn set(path: &Path, point: Point, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        let key = (path.to_path_buf(), point);
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), Box::new(hook));
        HookGuard(key)
    }

    /// Run `hook` in the next staged copy that reads the source file at
    /// `path`: after the file is opened and the identity and marks of its
    /// handle are read, before its first byte is.
    pub fn while_reading(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        set(path, Point::Reading, hook)
    }

    /// Run `hook` in the next staged copy whose file at `path`, its final
    /// path, is staged: after its bytes are written into the stage, synced
    /// and named there, before they are read back.
    pub fn before_readback(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        set(path, Point::Readback, hook)
    }

    /// Run `hook` in the next publication of a staged copy to `path`:
    /// after the copy took that name, before the folder that holds the name
    /// is synced.
    pub fn after_named(path: &Path, hook: impl FnOnce() + Send + 'static) -> HookGuard {
        set(path, Point::Named, hook)
    }

    pub(crate) fn run(point: Point, path: &Path) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(path.to_path_buf(), point));
        if let Some(hook) = hook {
            hook();
        }
    }
}

pub(crate) fn file_stat_from_cap(meta: &cap_std::fs::Metadata) -> FileStat {
    FileStat {
        size: if meta.is_dir() { 0 } else { meta.len() },
        mtime: mtime_secs_cap(meta),
        mtime_ns: mtime_ns_cap(meta),
        is_dir: meta.is_dir(),
    }
}

/// The stat of a write's target at `rel_path`, from its `lstat`: a writable
/// regular file, or the refusal of a special file or a read-only one.
fn writable_target_stat(
    metadata: &cap_std::fs::Metadata,
    rel_path: &std::path::Path,
) -> Result<FileStat> {
    regular_file(metadata, rel_path)?;
    if metadata.permissions().readonly() {
        return Err(ChanError::Io(format!(
            "path is read-only: {}",
            rel_path.display()
        )));
    }
    Ok(file_stat_from_cap(metadata))
}

pub(crate) fn path_kind_cap(ft: &cap_std::fs::FileType) -> fs_ops::PathKind {
    if ft.is_dir() {
        return fs_ops::PathKind::Directory;
    }
    if ft.is_symlink() {
        return fs_ops::PathKind::Symlink;
    }
    if ft.is_file() {
        return fs_ops::PathKind::RegularFile;
    }
    #[cfg(unix)]
    {
        use cap_std::fs::FileTypeExt;
        if ft.is_fifo() {
            return fs_ops::PathKind::Fifo;
        }
        if ft.is_socket() {
            return fs_ops::PathKind::Socket;
        }
        if ft.is_block_device() {
            return fs_ops::PathKind::BlockDevice;
        }
        if ft.is_char_device() {
            return fs_ops::PathKind::CharDevice;
        }
    }
    fs_ops::PathKind::Other
}

/// Human-readable name for a cap-std `FileType`. Mirrors
/// `fs_ops::describe_file_kind`. cap-std exposes the same is_*
/// predicates plus the unix-only fifo/socket/char/block via
/// `FileTypeExt`.
pub(crate) fn describe_cap_file_kind(ft: &cap_std::fs::FileType) -> &'static str {
    if ft.is_dir() {
        return "directory";
    }
    if ft.is_symlink() {
        return "symlink";
    }
    if ft.is_file() {
        return "regular";
    }
    #[cfg(unix)]
    {
        use cap_std::fs::FileTypeExt;
        if ft.is_fifo() {
            return "fifo";
        }
        if ft.is_socket() {
            return "socket";
        }
        if ft.is_char_device() {
            return "char_device";
        }
        if ft.is_block_device() {
            return "block_device";
        }
    }
    "unknown"
}

/// cap-std equivalent of `fs_ops::ensure_regular_file`. Lstat
/// through the sandboxed `Dir`; refuse anything that isn't a real
/// regular file (symlink / FIFO / socket / device / directory).
pub(crate) fn ensure_regular_file_in(dir: &cap_std::fs::Dir, rel: &std::path::Path) -> Result<()> {
    let meta = dir.symlink_metadata(rel).map_err(|e| map_cap_err(e, rel))?;
    regular_file(&meta, rel)
}

/// Refuse `folder`, the folder `rel_path` names, where its permissions say
/// it is read-only, as a write's preflight refuses it.
fn refuse_read_only_folder(folder: &cap_std::fs::Dir, rel_path: &std::path::Path) -> Result<()> {
    let metadata = folder
        .dir_metadata()
        .map_err(|error| map_cap_err(error, rel_path))?;
    if metadata.permissions().readonly() {
        return Err(ChanError::Io(format!(
            "destination directory is read-only: {}",
            rel_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."))
                .display()
        )));
    }
    Ok(())
}

/// A folder on the way to a path, as [`judge_on_the_way`] finds it.
enum OnTheWay {
    /// A directory, or a symlink inside the root to one.
    Folder,
    /// Nothing has the name.
    Missing,
    /// Anything else, with the error a staged write of the path answers
    /// for it.
    Other(ChanError),
}

/// What `at`, a folder on the way to `rel_path` under the root handle `dir`,
/// is. A look that follows no link finds a directory, a folder, or nothing,
/// missing, and a look that fails otherwise is its error. Anything else is
/// opened as this root's opens open a folder on the way, following a
/// symlink inside the root: a link to a directory is a folder, and what
/// that open refuses is the error a staged write of `rel_path` answers for
/// the entry ([`RootedFs::stage_atomic_stream`]), for its look at the path
/// meets it the same way: on Unix `ENOTDIR` for a file, a special file or a
/// link to a file, and [`ChanError::SymlinkEscape`] for a link out of the
/// root. A link that leads nowhere, which that open finds missing, is the
/// error the write's `create_dir_all` meets at its name
/// ([`name_taken_on_the_way`]).
fn judge_on_the_way(
    dir: &cap_std::fs::Dir,
    at: &std::path::Path,
    rel_path: &std::path::Path,
) -> Result<OnTheWay> {
    match dir.symlink_metadata(at) {
        Ok(looked) if looked.is_dir() => return Ok(OnTheWay::Folder),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OnTheWay::Missing);
        }
        Err(error) => return Err(map_cap_err(error, rel_path)),
    }
    Ok(match dir.open_dir(at) {
        Ok(_) => OnTheWay::Folder,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            OnTheWay::Other(name_taken_on_the_way(rel_path))
        }
        Err(error) => OnTheWay::Other(map_cap_err(error, rel_path)),
    })
}

/// The error a staged write of `rel_path` answers for a symlink on the way
/// that leads nowhere: its look at the path finds nothing there, and its
/// `create_dir_all` then meets the link's name taken by something that is
/// not a directory and answers that `mkdir`'s refusal of a taken name.
fn name_taken_on_the_way(rel_path: &std::path::Path) -> ChanError {
    #[cfg(unix)]
    let error = std::io::Error::from_raw_os_error(libc::EEXIST);
    #[cfg(windows)]
    let error = std::io::Error::from_raw_os_error(
        windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS as i32,
    );
    #[cfg(not(any(unix, windows)))]
    let error = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
    map_cap_err(error, rel_path)
}

/// The folders above `rel_path` under the root handle `dir`
/// ([`MissingFolders`]): each folder on the way is judged by
/// [`judge_on_the_way`], shallowest first, until the first that is
/// missing, and every folder from that one down is missing without a look.
/// `rel_path`'s own last component is not judged, and nothing is made.
fn missing_folders_in(
    dir: &cap_std::fs::Dir,
    rel_path: &std::path::Path,
) -> Result<MissingFolders> {
    let folder = rel_path.parent().unwrap_or(std::path::Path::new(""));
    missing_folders_of(dir, folder, rel_path)
}

/// [`missing_folders_in`] for the folders of `folder` itself, its last one
/// included: each is judged on the way to `rel_path`, which an error
/// names.
fn missing_folders_of(
    dir: &cap_std::fs::Dir,
    folder: &std::path::Path,
    rel_path: &std::path::Path,
) -> Result<MissingFolders> {
    let mut existing = std::path::PathBuf::new();
    let mut missing = Vec::new();
    let mut at = std::path::PathBuf::new();
    for component in folder.components() {
        at.push(component);
        if missing.is_empty() {
            match judge_on_the_way(dir, &at, rel_path)? {
                OnTheWay::Folder => {
                    existing.clone_from(&at);
                    continue;
                }
                OnTheWay::Missing => {}
                OnTheWay::Other(error) => return Err(error),
            }
        }
        missing.push(fs_ops::rel_path_text(&at));
    }
    Ok(MissingFolders {
        existing: fs_ops::rel_path_text(&existing),
        missing,
    })
}

/// The folder `rel_path` names under the root handle `dir`, which must
/// exist: opened as this root's opens resolve a path, a symlink inside the
/// root to a directory followed, and with nothing made. A folder missing on
/// the way is [`ChanError::NotFound`] naming the folder `rel_path` names,
/// `not found: <folder>`; anything else on the way that is not a folder,
/// a symlink that leads nowhere included, answers what
/// [`missing_folders_in`] answers for it.
fn existing_folder(dir: &cap_std::fs::Dir, rel_path: &std::path::Path) -> Result<cap_std::fs::Dir> {
    let Some(parent) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return dir
            .try_clone()
            .map_err(|error| map_cap_err(error, rel_path));
    };
    open_folder_on_the_way(dir, parent, rel_path)
}

/// The folder `folder` names under the root handle `dir`, on the way to
/// `rel_path`, as [`existing_folder`] opens a path's folder: a folder
/// missing on the way, `folder` included, is [`ChanError::NotFound`]
/// naming `folder`, and anything else on the way that is not a folder
/// answers what [`missing_folders_of`] answers for it.
fn open_folder_on_the_way(
    dir: &cap_std::fs::Dir,
    folder: &std::path::Path,
    rel_path: &std::path::Path,
) -> Result<cap_std::fs::Dir> {
    match dir.open_dir(folder) {
        Ok(opened) => Ok(opened),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            missing_folders_of(dir, folder, rel_path)?;
            Err(ChanError::NotFound(format!(
                "not found: {}",
                fs_ops::rel_path_text(folder)
            )))
        }
        Err(error) => Err(map_cap_err(error, rel_path)),
    }
}

/// Canonicalize a workspace-relative POSIX path for use as a mapping key.
/// Strips a leading `./` and a trailing `/`; leaves an empty string
/// for the workspace root. We intentionally do NOT collapse `..` here;
/// the rename API rejects those upstream via the cap-std sandbox.
pub(crate) fn canonical_posix(p: &str) -> String {
    let s = p.strip_prefix("./").unwrap_or(p);
    s.trim_end_matches('/').to_string()
}

/// Whether `to` sits strictly inside `from`. Both facades create the
/// destination before they read the source, so a destination inside the
/// source is enumerated as one of its own entries and recurses without
/// bound. Refused up front in preference to relying on the rename lane's
/// `EINVAL`, which neither the cross-device fallback nor either copy lane
/// reaches. `to == from` is deliberately not this rule's business: it
/// terminates on its own and the existing already-exists refusal names it
/// more accurately.
///
/// Both arguments must already be canonical, root-relative POSIX paths:
/// `wire_rel` output on the tree lane, `fs_ops::rel_path_text(rel(..))`
/// output on the workspace one.
pub(crate) fn descends_into(from: &str, to: &str) -> bool {
    to.strip_prefix(from)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Split a basename into `(stem, ext)` where `ext` includes the leading
/// dot, for collision-suffix insertion ("foo.md" -> ("foo", ".md") so a
/// collision becomes "foo copy.md"). A dotfile with no other extension
/// ("`.gitignore`") or a name with no dot keeps the whole name as stem
/// and an empty ext, so the suffix appends at the end ("`.gitignore`" ->
/// "`.gitignore copy`"). A trailing dot is treated as part of the stem.
pub(crate) fn split_name_ext(name: &str) -> (String, String) {
    match name.rfind('.') {
        // A leading dot at index 0 is a dotfile prefix, not an ext.
        Some(idx) if idx > 0 && idx < name.len() - 1 => {
            (name[..idx].to_string(), name[idx..].to_string())
        }
        _ => (name.to_string(), String::new()),
    }
}

#[cfg(test)]
mod loaded_text_tests {
    use super::*;

    fn hex(hash: [u8; 32]) -> String {
        hash.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn loaded_text_sha256_is_the_sha256_of_the_texts_utf8_bytes() {
        assert_eq!(
            hex(loaded_text_sha256("")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(loaded_text_sha256("loaded")),
            "2cab953f2b3607b36259abeb3703329d6b301b31277402ebf9f2b3b93e31dd53"
        );
    }

    /// A read that ever stripped a byte-order mark or folded a line ending
    /// would hand a writer a text that hashes unlike its file, and every
    /// conditional save of that file would conflict.
    #[test]
    fn a_text_read_hashes_as_the_files_bytes_on_disk() {
        use sha2::{Digest, Sha256};
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let bytes = "\u{feff}one\r\ntwo\rthree\n\u{e9}\n".as_bytes();
        std::fs::write(root.path().join("note.md"), bytes).unwrap();
        let on_disk: [u8; 32] = Sha256::digest(bytes).into();

        let (text, _) = rooted.read_text_with_stat("note.md").unwrap();
        assert_eq!(loaded_text_sha256(&text), on_disk);

        let mut streamed = String::new();
        rooted
            .read_text_with_stat_chunked("note.md", 3, |event| {
                if let TextReadEvent::Chunk(chunk) = event {
                    streamed.push_str(chunk);
                }
                true
            })
            .unwrap();
        assert_eq!(loaded_text_sha256(&streamed), on_disk);
    }

    /// When a test changes the file a chunked read reads.
    #[derive(Clone, Copy)]
    enum Changed {
        /// Once the read has said its meta, before any chunk.
        AfterMeta,
        /// Once the read has streamed its first chunk.
        AfterFirstChunk,
    }

    /// A chunked read of `note.md`, holding "important text", in chunks of
    /// four bytes, whose file `change` changes in place `when`: the text the
    /// read streamed, whether it said `done`, and whether it failed.
    fn read_changed_in_place(
        when: Changed,
        change: impl FnOnce(&std::path::Path),
    ) -> (String, bool, bool) {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        let mut change = Some(change);
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {
                    if matches!(when, Changed::AfterMeta) {
                        if let Some(change) = change.take() {
                            change(&file);
                        }
                    }
                }
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if let Some(change) = change.take() {
                        change(&file);
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        (streamed, done, result.is_err())
    }

    /// A read never says `done` over fewer bytes than its meta announced: a
    /// file another program truncates in place after the meta ends the read
    /// early, and the read fails instead, so no reader takes the prefix for
    /// the whole file.
    #[test]
    fn a_chunked_read_of_a_file_truncated_after_its_meta_fails_rather_than_says_done() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterMeta, |file| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_len(3)
                .unwrap();
        });
        assert_eq!(
            (done, failed),
            (false, true),
            "(said done, failed) over a truncated file; streamed {streamed:?}"
        );
    }

    /// A read never says `done` over a file written while it was read: one
    /// appended to after the meta is not the file the meta announced, and
    /// the read fails once it finds the handle's size or modification time
    /// moved, though no byte of what it read is wrong.
    #[test]
    fn a_chunked_read_of_a_file_appended_to_while_it_is_read_fails_rather_than_says_done() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterMeta, |file| {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(file)
                .unwrap()
                .write_all(b" and more")
                .unwrap();
        });
        assert_eq!(
            (done, failed),
            (false, true),
            "(said done, failed) over a file appended to; streamed {streamed:?}"
        );
    }

    /// Nor over a file truncated and written again, larger, once the read
    /// has streamed a part of it: the read then holds the old file's first
    /// bytes and the new file's rest, a text no version of the file held,
    /// and fails rather than hand that over as the file.
    #[test]
    fn a_chunked_read_of_a_file_rewritten_larger_while_it_is_read_fails_rather_than_says_done() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterFirstChunk, |file| {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(file)
                .unwrap();
            file.write_all(b"a different, longer text").unwrap();
        });
        assert_eq!(
            (done, failed),
            (false, true),
            "(said done, failed) over a file rewritten larger mid-read; streamed {streamed:?}"
        );
    }

    /// Nor over a file written again in place at its own size, once the read
    /// has streamed a part of it: its size does not move, its modification
    /// time does. The file's time is set back before the read, so the
    /// rewrite's own time differs from it on a filesystem whose clock ticks
    /// coarser than the test runs.
    #[test]
    fn a_chunked_read_of_a_file_rewritten_at_its_size_while_it_is_read_fails_rather_than_says_done()
    {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(long_ago))
            .unwrap();
        let mut rewrite = true;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {}
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if std::mem::take(&mut rewrite) {
                        use std::io::Write;
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&file)
                            .unwrap()
                            .write_all(b"IMPORTANT TEXT")
                            .unwrap();
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        assert_eq!(
            (done, result.is_err()),
            (false, true),
            "(said done, failed) over a file rewritten at its size mid-read; streamed \
             {streamed:?}"
        );
    }

    /// Nor over a file written again in place at its own size whose
    /// modification time is put back before the read ends, as a tool that
    /// restores times does: its size and its modification time are the
    /// meta's again, and its change time is not.
    #[test]
    fn a_chunked_read_of_a_file_rewritten_with_its_time_put_back_fails_rather_than_says_done() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let mut rewrite = true;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {}
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if std::mem::take(&mut rewrite) {
                        use std::io::Write;
                        let mut handle =
                            std::fs::OpenOptions::new().write(true).open(&file).unwrap();
                        handle.write_all(b"IMPORTANT TEXT").unwrap();
                        handle
                            .set_times(std::fs::FileTimes::new().set_modified(modified))
                            .unwrap();
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!(
            (after.len(), after.modified().unwrap()),
            (14, modified),
            "fixture: the rewrite kept the size and put the time back"
        );
        assert_eq!(
            (done, result.is_err()),
            (false, true),
            "(said done, failed) over a file rewritten in place with its time put back; \
             streamed {streamed:?}"
        );
    }

    /// A file replaced by a rename while it is read reads whole: the handle
    /// holds the replaced file, which has no link left at the end, so the
    /// text it read to the end is a version the file held, though the last
    /// link's going moved its change time.
    #[cfg(unix)]
    #[test]
    fn a_chunked_read_of_a_file_renamed_over_while_it_is_read_reads_the_replaced_file_whole() {
        let (streamed, done, failed) = read_changed_in_place(Changed::AfterFirstChunk, |file| {
            let fresh = file.with_file_name("fresh.md");
            std::fs::write(&fresh, "another text").unwrap();
            std::fs::rename(&fresh, file).unwrap();
        });
        assert_eq!(
            (streamed.as_str(), done, failed),
            ("important text", true, false),
            "(streamed, said done, failed) over a file renamed over mid-read"
        );
    }

    /// A file written again in place with its time put back, whose name goes
    /// while another name still holds it, is still linked at the end: its
    /// change time decides, and the read fails.
    #[cfg(unix)]
    #[test]
    fn a_chunked_read_of_a_file_rewritten_while_another_name_holds_it_fails() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let file = root.path().join("note.md");
        std::fs::write(&file, "important text").unwrap();
        std::fs::hard_link(&file, root.path().join("other.md")).unwrap();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let mut rewrite = true;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("note.md", 4, |event| {
            match event {
                TextReadEvent::Meta(_) => {}
                TextReadEvent::Chunk(chunk) => {
                    streamed.push_str(chunk);
                    if std::mem::take(&mut rewrite) {
                        use std::io::Write;
                        let mut handle =
                            std::fs::OpenOptions::new().write(true).open(&file).unwrap();
                        handle.write_all(b"IMPORTANT TEXT").unwrap();
                        handle
                            .set_times(std::fs::FileTimes::new().set_modified(modified))
                            .unwrap();
                        std::fs::remove_file(&file).unwrap();
                    }
                }
                TextReadEvent::Done => done = true,
            }
            true
        });
        let other = std::fs::metadata(root.path().join("other.md")).unwrap();
        assert_eq!(
            (other.len(), other.modified().unwrap()),
            (14, modified),
            "fixture: the rewrite kept the size and put the time back"
        );
        assert_eq!(
            (done, result.is_err()),
            (false, true),
            "(said done, failed) over a still-linked file rewritten in place; streamed \
             {streamed:?}"
        );
    }

    /// A kernel attribute file that reports more than it holds (sysfs reports
    /// 4096) reads short with its stat unchanged, and fails: no text is taken
    /// for the file when fewer bytes came than its size said.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunked_read_of_a_kernel_attribute_that_reports_more_than_it_holds_fails() {
        let attribute = [
            "/sys/kernel/uevent_seqnum",
            "/sys/power/state",
            "/sys/kernel/profiling",
        ]
        .iter()
        .map(std::path::Path::new)
        .find(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() == 4096))
        .expect("a sysfs attribute that reports 4096 bytes");
        let rooted = RootedFs::open(attribute.parent().unwrap().to_path_buf(), 1024).unwrap();
        let name = attribute.file_name().unwrap().to_str().unwrap();
        let mut size = None;
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked(name, 64, |event| {
            match event {
                TextReadEvent::Meta(stat) => size = Some(stat.size),
                TextReadEvent::Chunk(_) => {}
                TextReadEvent::Done => done = true,
            }
            true
        });
        assert_eq!(
            (size, done, result.is_err()),
            (Some(4096), false, true),
            "(the size the meta announced, said done, failed) over {}: {result:?}",
            attribute.display()
        );
    }

    /// A kernel pseudo-file, which reports no size and holds text, and whose
    /// stat does not move while it is read: it loads whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chunked_read_of_a_file_that_holds_more_than_its_size_reads_it_whole_and_says_done() {
        let root = std::path::PathBuf::from(format!("/proc/{}", std::process::id()));
        let rooted = RootedFs::open(root, 1024).unwrap();
        let mut size = None;
        let mut streamed = String::new();
        let mut done = false;
        let result = rooted.read_text_with_stat_chunked("status", 64, |event| {
            match event {
                TextReadEvent::Meta(stat) => size = Some(stat.size),
                TextReadEvent::Chunk(chunk) => streamed.push_str(chunk),
                TextReadEvent::Done => done = true,
            }
            true
        });
        assert_eq!(
            (size, done, result.is_err(), streamed.contains("Pid:")),
            (Some(0), true, false, true),
            "(the size the meta announced, said done, failed, read its text) over a pseudo-file: \
             {result:?}"
        );
    }
}

#[cfg(test)]
mod mutation_tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn rename_refuses_destination_through_directory_symlink_alias() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::write(root.path().join("a/note.txt"), "source").unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        let result = rooted.rename("a", "link/x/y");
        let stray = root.path().join("a/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "rename={result:?}; stray source directory={stray}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("a/note.txt")).unwrap(),
            "source"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rename_refuses_destination_through_symlink_to_source_descendant() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir_all(root.path().join("a/sub")).unwrap();
        std::os::unix::fs::symlink("a/sub", root.path().join("link")).unwrap();
        let result = rooted.rename("a", "link/x/y");
        let stray = root.path().join("a/sub/x").exists();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "rename={result:?}; stray source directory={stray}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_refuses_destination_through_directory_symlink_alias() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::write(root.path().join("a/note.txt"), "source").unwrap();
        std::os::unix::fs::symlink("a", root.path().join("link")).unwrap();
        let result = rooted.copy("a", "link/x/y");
        let stray = root.path().join("a/x").exists();
        let entries: Vec<_> = fs::read_dir(root.path().join("a"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            matches!(&result, Err(ChanError::DestinationInsideSource(_))) && !stray,
            "copy={result:?}; stray source directory={stray}; source entries={entries:?}"
        );
        assert_eq!(entries, ["note.txt"]);
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            2,
            "no copy stage remains"
        );
    }

    #[cfg(unix)]
    #[test]
    fn mutations_allow_destination_through_sibling_symlink_alias() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::create_dir(root.path().join("b")).unwrap();
        fs::write(root.path().join("a/note.txt"), "source").unwrap();
        std::os::unix::fs::symlink("b", root.path().join("link")).unwrap();
        rooted.copy("a", "link/copied").unwrap();
        rooted.rename("a", "link/moved").unwrap();
        for rel in ["b/copied/note.txt", "b/moved/note.txt"] {
            assert_eq!(fs::read_to_string(root.path().join(rel)).unwrap(), "source");
        }
        assert!(!root.path().join("a").exists());
    }

    #[test]
    fn mutations_refuse_destination_through_case_alias() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("probe")).unwrap();
        if !root.path().join("PROBE").is_dir() {
            eprintln!("skipping case alias checks: filesystem is case-sensitive");
            return;
        }
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let renamed = rooted.rename("probe", "PROBE/x/y");
        let copied = rooted.copy("probe", "PROBE/z/y");
        assert!(
            matches!(&renamed, Err(ChanError::DestinationInsideSource(_)))
                && matches!(&copied, Err(ChanError::DestinationInsideSource(_)))
                && fs::read_dir(root.path().join("probe")).unwrap().count() == 0,
            "rename={renamed:?}; copy={copied:?}"
        );
    }

    #[test]
    fn directory_copy_cleans_stage_after_transfer_failure() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 16).unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        for name in ["a.bin", "b.bin", "c.bin"] {
            fs::write(source.join(name), "source bytes").unwrap();
        }
        // Choose the final enumerated child so earlier copies really land.
        let last = fs::read_dir(&source)
            .unwrap()
            .last()
            .unwrap()
            .unwrap()
            .path();
        fs::write(&last, [b'x'; 17]).unwrap();
        let result = rooted.copy("source", "target");
        let partial = fs::read_dir(root.path().join("target")).map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>()
        });
        eprintln!("copy={result:?}; partial destination={partial:?}");
        assert!(matches!(result, Err(ChanError::WriteTooLarge { .. })));
        assert!(!root.path().join("target").exists());
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            1,
            "no stage remains"
        );
        assert_eq!(fs::read(&last).unwrap(), [b'x'; 17]);
        assert_eq!(fs::read_dir(&source).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_preflights_non_utf8_names_and_symlinks() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        for non_utf8 in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            let source = root.path().join("source");
            fs::create_dir(&source).unwrap();
            fs::write(source.join("a.md"), "note").unwrap();
            if non_utf8 {
                if let Err(error) = fs::write(
                    source.join(std::ffi::OsStr::from_bytes(b"bad\xff")),
                    "opaque",
                ) {
                    eprintln!(
                        "skipping non-UTF-8 case: filesystem refused the fixture name: {error}"
                    );
                    continue;
                }
            } else {
                symlink("a.md", source.join("link")).unwrap();
            }
            let result = rooted.copy("source", "target");
            eprintln!(
                "non_utf8={non_utf8}; copy={result:?}; target exists={}",
                root.path().join("target").exists()
            );
            assert!(result.is_err());
            if non_utf8 {
                assert!(result.unwrap_err().to_string().contains("non-UTF-8"));
            }
            assert!(!root.path().join("target").exists());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
            assert_eq!(fs::read_to_string(source.join("a.md")).unwrap(), "note");
            assert_eq!(fs::read_dir(&source).unwrap().count(), 2);
        }
    }

    #[test]
    fn directory_copy_omits_atomic_write_temporaries() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).unwrap();
        fs::create_dir_all(root.path().join("source/nested")).unwrap();
        for name in [".CHAN-WRITE-user", ".chan-writer", ".hidden"] {
            fs::write(root.path().join("source").join(name), b"user").unwrap();
        }
        rooted
            .write_atomic_stream("source/nested/save.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let temporary = fs::read_dir(root.path().join("source/nested"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name();
                assert!(fs_ops::is_atomic_write_temp_name(
                    &temporary.to_string_lossy()
                ));
                let stage = root.path().join("source").join(temporary);
                fs::create_dir(&stage).unwrap();
                fs::write(stage.join("partial.bin"), b"partial").unwrap();
                let copied = rooted.copy("source", "target").unwrap();
                let mut paths = copied.created;
                paths.sort();
                assert_eq!(
                    paths,
                    [
                        "target/.CHAN-WRITE-user",
                        "target/.chan-writer",
                        "target/.hidden"
                    ],
                    "copy must omit the live temporary and its reserved stage"
                );
                assert_eq!(fs::read_dir(root.path().join("target")).unwrap().count(), 4);
                assert_eq!(
                    fs::read_dir(root.path().join("target/nested"))
                        .unwrap()
                        .count(),
                    0
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(
            fs::read(root.path().join("source/nested/save.bin")).unwrap(),
            b"partial"
        );
    }

    /// A copy of a folder holding the trash's hidden name, as a folder with
    /// a file and as a file, leaves both out and copies the names beside
    /// the prefix; on Unix the preflight does not read a link inside the
    /// hidden folder as a copy source either.
    #[test]
    fn directory_copy_omits_the_trash_hidden_name() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).unwrap();
        fs::create_dir_all(root.path().join("source/.chan-trash-del-1/deeper")).unwrap();
        fs::write(
            root.path().join("source/.chan-trash-del-1/deeper/inner.md"),
            b"moving",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("absent", root.path().join("source/.chan-trash-del-1/link"))
            .unwrap();
        fs::write(root.path().join("source/.chan-trash-del-2"), b"moving").unwrap();
        for name in [".chan-trash-delx", "chan-trash-del-1"] {
            fs::write(root.path().join("source").join(name), b"user").unwrap();
        }
        for skip_control_dirs in [false, true] {
            rooted
                .preflight_tree("source", skip_control_dirs)
                .expect("a hidden folder is not a copy source");
        }

        let copied = rooted.copy("source", "target").unwrap();

        let mut paths = copied.created;
        paths.sort();
        assert_eq!(
            paths,
            ["target/.chan-trash-delx", "target/chan-trash-del-1"]
        );
        assert_eq!(fs::read_dir(root.path().join("target")).unwrap().count(), 2);
        assert_eq!(
            fs::read(root.path().join("source/.chan-trash-del-1/deeper/inner.md")).unwrap(),
            b"moving"
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_preflight_ignores_atomic_write_temporaries() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir_all(root.path().join("source/nested")).unwrap();
        rooted
            .write_atomic_stream("source/nested/save.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let temporary = fs::read_dir(root.path().join("source/nested"))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .file_name();
                assert!(fs_ops::is_atomic_write_temp_name(
                    &temporary.to_string_lossy()
                ));
                let stage = root.path().join("source").join(temporary);
                fs::create_dir(&stage).unwrap();
                std::os::unix::fs::symlink("absent", stage.join("link")).unwrap();
                for skip_control_dirs in [false, true] {
                    rooted
                        .preflight_tree("source", skip_control_dirs)
                        .expect("a reserved subtree is not a copy source");
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn directory_copy_records_final_paths_and_skips_control_dirs() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        for dir in ["sub", ".chan", ".git", ".hg"] {
            let path = root.path().join("source").join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("note.md"), "note").unwrap();
        }
        let copied = rooted.copy("source", "new/target").unwrap();
        assert_eq!(copied.created, ["new/target/sub/note.md"]);
        assert_eq!(
            fs::read_to_string(root.path().join(&copied.created[0])).unwrap(),
            "note"
        );
        assert_eq!(
            fs::read_dir(root.path().join("new/target"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(fs::read_dir(root.path().join("new")).unwrap().count(), 1);
    }

    #[test]
    fn rename_refuses_to_overwrite_existing_file() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("a.md"), "source content").unwrap();
        fs::write(root.path().join("b.md"), "destination content").unwrap();
        let result = rooted.rename("a.md", "b.md");
        eprintln!(
            "rename={result:?}; source={:?}; destination={:?}",
            fs::read_to_string(root.path().join("a.md")),
            fs::read_to_string(root.path().join("b.md"))
        );
        assert!(matches!(result, Err(ChanError::PathAlreadyExists(path)) if path == "b.md"));
        assert_eq!(
            fs::read_to_string(root.path().join("a.md")).unwrap(),
            "source content"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("b.md")).unwrap(),
            "destination content"
        );
    }

    #[test]
    fn rename_to_missing_and_case_only_paths_preserves_content() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("notes.md"), "note").unwrap();
        rooted.rename("notes.md", "Notes.md").unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("Notes.md")).unwrap(),
            "note"
        );
        rooted.rename("Notes.md", "new/parent/note.md").unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("new/parent/note.md")).unwrap(),
            "note"
        );
        assert!(!root.path().join("Notes.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rename_allows_same_file_hard_link() {
        use std::os::unix::fs::MetadataExt;

        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("notes.md"), "note").unwrap();
        fs::hard_link(root.path().join("notes.md"), root.path().join("alias.md")).unwrap();
        let original = fs::metadata(root.path().join("notes.md")).unwrap();
        let identity = (original.dev(), original.ino());
        rooted.rename("notes.md", "alias.md").unwrap();
        let destination = root.path().join("alias.md");
        assert_eq!(fs::read_to_string(&destination).unwrap(), "note");
        let metadata = fs::metadata(&destination).unwrap();
        assert_eq!((metadata.dev(), metadata.ino()), identity);
        let source = fs::metadata(root.path().join("notes.md")).unwrap();
        assert_eq!((source.dev(), source.ino()), identity);
    }

    #[cfg(unix)]
    #[test]
    fn rename_onto_a_hard_link_keeps_both_names_if_the_link_changes() {
        for replace in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            let source = root.path().join("a.md");
            let link = root.path().join("b.md");
            fs::write(&source, "source").unwrap();
            fs::hard_link(&source, &link).unwrap();
            let expected = rooted.preflight_rename("a.md", "b.md").unwrap();
            assert_eq!(expected, RenameDestination::Source { directory: false });
            let raced = link.clone();
            rename_window::set(move || {
                if replace {
                    let fresh = raced.with_file_name("fresh");
                    fs::write(&fresh, "replacement").unwrap();
                    fs::rename(fresh, raced).unwrap();
                } else {
                    fs::remove_file(raced).unwrap();
                }
            });
            let result = rooted.rename_checked("a.md", "b.md", Some(expected));
            assert!(
                result.is_err(),
                "a changed hard link was accepted: {result:?}"
            );
            assert_eq!(fs::read(source).unwrap(), b"source");
            if replace {
                assert_eq!(fs::read(link).unwrap(), b"replacement");
            } else {
                assert!(!link.try_exists().unwrap());
            }
        }
    }

    #[test]
    fn resolve_free_name_rejects_invalid_paths() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        assert!(matches!(
            rooted.resolve_free_name("../escape", "a.md"),
            Err(ChanError::PathEscape)
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("..", root.path().join("escape")).unwrap();
            assert!(matches!(
                rooted.resolve_free_name("escape", "a.md"),
                Err(ChanError::SymlinkEscape(_))
            ));
        }
    }

    #[test]
    fn resolve_free_name_reserves_batch_names_without_regard_to_case() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        let reserved =
            std::collections::HashSet::from(["notes/Note.md".into(), "notes/note COPY.MD".into()]);
        assert_eq!(
            rooted
                .resolve_free_name_excluding("notes", "note.md", &reserved)
                .unwrap(),
            "notes/note copy 2.md"
        );
    }

    #[test]
    fn rename_refuses_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("a.md"), "note").unwrap();
        fs::create_dir(root.path().join("target")).unwrap();
        assert!(rooted.rename("a.md", "target").is_err());
        assert_eq!(
            fs::read_to_string(root.path().join("a.md")).unwrap(),
            "note"
        );
        assert!(root.path().join("target").is_dir());
    }

    fn copy_stages(dir: &std::path::Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("chan-copy"))
            .collect()
    }

    #[test]
    fn a_file_copy_keeps_a_file_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("mine.txt"), "mine").unwrap();
        let theirs = root.path().join("taken.txt");
        copy_window::set(move || fs::write(theirs, "theirs").unwrap());

        let result = rooted.copy("mine.txt", "taken.txt");
        eprintln!(
            "copy={result:?}; taken.txt={:?}",
            fs::read_to_string(root.path().join("taken.txt"))
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.txt"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("taken.txt")).unwrap(),
            "theirs",
            "the file created inside the window survives"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("mine.txt")).unwrap(),
            "mine"
        );
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    #[test]
    fn a_directory_copy_keeps_an_empty_directory_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/inner.txt"), "inner").unwrap();
        let theirs = root.path().join("dst");
        // POSIX rename(2) replaces an empty destination directory, so this
        // is the directory form of the same clobber.
        copy_window::set(move || fs::create_dir(theirs).unwrap());

        let result = rooted.copy("src", "dst");
        eprintln!(
            "copy={result:?}; dst entries={:?}",
            fs::read_dir(root.path().join("dst")).map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "dst"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert!(
            root.path().join("dst").is_dir(),
            "the directory created inside the window survives"
        );
        assert!(
            !root.path().join("dst/inner.txt").exists(),
            "nothing is moved into it"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("src/inner.txt")).unwrap(),
            "inner"
        );
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    /// Through the copy arm, another writer renames a file over the
    /// destination the publication created and wrote, before the copy is
    /// proved: the copy is a write conflict naming that file's time, the
    /// file stays, and the source and the folder are as they were.
    #[cfg(unix)]
    #[test]
    fn a_file_copy_whose_copied_destination_is_replaced_before_it_is_proved_is_a_write_conflict() {
        use crate::no_replace::hooks::{self, Arm, Point};
        use std::cell::Cell;
        use std::rc::Rc;

        let _forced = hooks::force(Arm::Copy);
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("mine.txt"), "mine").unwrap();
        let target = root.path().join("copied.txt");
        let fired = Rc::new(Cell::new(false));
        hooks::at(Point::CopySynced, {
            let (fired, target) = (Rc::clone(&fired), target.clone());
            move || {
                fired.set(true);
                let sibling = target.with_extension("theirs");
                fs::write(&sibling, "theirs")?;
                fs::rename(sibling, target)
            }
        });

        let result = rooted.copy("mine.txt", "copied.txt");

        assert!(fired.get(), "the other writer never acted");
        let modified = fs::symlink_metadata(&target).unwrap().modified().unwrap();
        let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
        let theirs = i64::try_from(since.as_nanos()).unwrap();
        match result {
            Err(ChanError::WriteConflict { current_mtime_ns }) => {
                assert_eq!(current_mtime_ns, Some(theirs));
            }
            other => panic!("want WriteConflict, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), "theirs");
        assert_eq!(
            fs::read_to_string(root.path().join("mine.txt")).unwrap(),
            "mine"
        );
        let mut names: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["copied.txt", "mine.txt"], "nothing else is left");
    }

    #[test]
    fn a_directory_copy_names_the_destination_in_a_utf8_refusal() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/inner.md"), b"\xff\xfe not text").unwrap();

        let refused = rooted.copy("src", "dst");
        eprintln!("copy={refused:?}");

        assert!(
            matches!(&refused, Err(ChanError::NonUtf8EditableText(message))
                if message.ends_with(": dst/inner.md") && !message.contains("chan-copy")),
            "the refusal names the destination, not the stage: {refused:?}"
        );
        assert!(!root.path().join("dst").exists());
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    #[test]
    fn a_rename_keeps_a_file_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("mine.md"), "mine").unwrap();
        let theirs = root.path().join("taken.md");
        rename_window::set(move || fs::write(theirs, "theirs").unwrap());

        let result = rooted.rename("mine.md", "taken.md");
        eprintln!(
            "rename={result:?}; taken.md={:?}; mine.md={:?}",
            fs::read_to_string(root.path().join("taken.md")),
            fs::read_to_string(root.path().join("mine.md"))
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.md"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("taken.md")).unwrap(),
            "theirs",
            "the file created inside the window survives"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("mine.md")).unwrap(),
            "mine",
            "the source stays where it was"
        );
    }

    /// A planned rename ends in the checked rename's commit, so a file made
    /// at its free destination after every look, inside the commit's window,
    /// is kept and the rename is `PathAlreadyExists`.
    #[test]
    fn a_planned_rename_keeps_a_file_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("mine.md"), "mine").unwrap();
        let look = rooted.plan_rename("mine.md", "taken.md", None).unwrap();
        assert_eq!(look.destination(), RenameDestination::Absent);
        let theirs = root.path().join("taken.md");
        rename_window::set(move || fs::write(theirs, "theirs").unwrap());

        let result = rooted.rename_planned(&look);

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "taken.md"),
            "a destination created inside the window must be a conflict: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("taken.md")).unwrap(),
            "theirs"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("mine.md")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn a_rename_keeps_an_empty_directory_created_inside_the_race_window() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/inner.md"), "inner").unwrap();
        let theirs = root.path().join("dst");
        // POSIX rename(2) replaces an empty destination directory, so this
        // is the directory form of the same clobber.
        rename_window::set(move || fs::create_dir(theirs).unwrap());

        let result = rooted.rename("src", "dst");
        eprintln!(
            "rename={result:?}; dst entries={:?}",
            fs::read_dir(root.path().join("dst")).map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
        );

        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(ref path)) if path == "dst"),
            "a destination created after the check must be a conflict: {result:?}"
        );
        assert!(
            root.path().join("src/inner.md").exists(),
            "the source stays where it was"
        );
        assert!(
            !root.path().join("dst/inner.md").exists(),
            "nothing is moved into the directory created inside the window"
        );
    }

    /// A panic between creating the stage and publishing it, which
    /// `run_blocking` surfaces as a `JoinError`, must not strand the stage
    /// beside the destination.
    #[test]
    fn a_copy_that_panics_before_publishing_leaves_no_stage() {
        let mut left_behind = Vec::new();
        for (from, to) in [("mine.txt", "copied.txt"), ("src", "dst")] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            fs::write(root.path().join("mine.txt"), "mine").unwrap();
            fs::create_dir(root.path().join("src")).unwrap();
            fs::write(root.path().join("src/inner.txt"), "inner").unwrap();
            copy_window::set(|| panic!("copy interrupted inside the publish window"));

            let unwound =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rooted.copy(from, to)));

            assert!(
                unwound.is_err(),
                "the hook panics inside the copy of {from}"
            );
            assert!(!root.path().join(to).exists());
            left_behind.extend(
                copy_stages(root.path())
                    .into_iter()
                    .map(|stage| format!("{from}: {stage}")),
            );
        }
        assert_eq!(
            left_behind,
            Vec::<String>::new(),
            "a copy that panicked left its stage behind"
        );
    }

    /// The atomic writer decides whether to validate UTF-8 from the path it
    /// writes, so a file copy must write under a name that classifies like
    /// its destination.
    #[test]
    fn a_file_copy_to_a_markdown_name_refuses_non_utf8_bytes() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
        fs::write(root.path().join("blob.bin"), b"\xff\xfe not text").unwrap();
        fs::write(root.path().join("plain.bin"), "text").unwrap();

        let refused = rooted.copy("blob.bin", "note.md");
        eprintln!(
            "copy={refused:?}; note.md exists={}",
            root.path().join("note.md").exists()
        );

        assert!(
            matches!(refused, Err(ChanError::NonUtf8EditableText(_))),
            "a markdown destination must refuse non-UTF-8 bytes: {refused:?}"
        );
        let message = refused.unwrap_err().to_string();
        assert!(
            message.ends_with(": note.md") && !message.contains("chan-copy"),
            "the refusal names the destination, not the stage: {message}"
        );
        assert!(!root.path().join("note.md").exists());
        let copied = rooted.copy("plain.bin", "copied.md").unwrap();
        assert_eq!(copied.created, ["copied.md"]);
        assert_eq!(
            fs::read_to_string(root.path().join("copied.md")).unwrap(),
            "text"
        );
        assert_eq!(
            copy_stages(root.path()),
            Vec::<String>::new(),
            "no copy stage remains"
        );
    }

    /// Moves on a filesystem without the native no-replace rename, where a
    /// refused move can find its source already taken aside and has to put
    /// it back.
    #[cfg(unix)]
    mod link_arm {
        use super::*;
        use crate::no_replace::hooks::{self, Arm, Point};
        use std::cell::Cell;
        use std::os::unix::fs::MetadataExt as _;
        use std::path::Path;
        use std::rc::Rc;

        fn ino(path: &Path) -> u64 {
            fs::symlink_metadata(path).unwrap().ino()
        }

        fn read(path: &Path) -> String {
            fs::read_to_string(path).unwrap()
        }

        /// Names in `dir` from the namespace a move uses for a source it has
        /// taken aside.
        fn private_names(dir: &Path) -> Vec<String> {
            fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".chan-write-"))
                .collect()
        }

        /// Set `hook` at `point` of the next move on this thread and answer a
        /// flag the hook raises when it runs.
        fn at(
            point: Point,
            hook: impl FnOnce() -> std::io::Result<()> + 'static,
        ) -> Rc<Cell<bool>> {
            let fired = Rc::new(Cell::new(false));
            let flag = Rc::clone(&fired);
            hooks::at(point, move || {
                flag.set(true);
                hook()
            });
            fired
        }

        fn fixture() -> (tempfile::TempDir, RootedFs, u64) {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            fs::write(root.path().join("a.txt"), "mine").unwrap();
            let mine = ino(&root.path().join("a.txt"));
            (root, rooted, mine)
        }

        #[test]
        fn a_move_whose_destination_is_taken_after_its_look_puts_the_source_back() {
            let _forced = hooks::force(Arm::Link);
            let (root, rooted, mine) = fixture();
            let taken = at(Point::MoveChecked, {
                let to = root.path().join("b.txt");
                move || fs::write(to, "theirs")
            });

            let refused = rooted
                .move_entry(Path::new("a.txt"), Path::new("b.txt"))
                .unwrap_err();

            assert!(taken.get());
            assert!(
                matches!(refused, MoveRefused::Taken { kept_beside: None }),
                "{refused:?}"
            );
            assert_eq!(read(&root.path().join("a.txt")), "mine");
            assert_eq!(ino(&root.path().join("a.txt")), mine);
            assert_eq!(read(&root.path().join("b.txt")), "theirs");
            assert_eq!(private_names(root.path()), Vec::<String>::new());
        }

        #[test]
        fn a_refused_move_whose_source_name_was_taken_too_keeps_the_source_beside_it() {
            let _forced = hooks::force(Arm::Link);
            let (root, rooted, mine) = fixture();
            let taken = at(Point::MoveChecked, {
                let to = root.path().join("b.txt");
                move || fs::write(to, "theirs")
            });
            let retaken = at(Point::MoveDetached, {
                let from = root.path().join("a.txt");
                move || fs::write(from, "squatter")
            });

            let refused = rooted
                .move_entry(Path::new("a.txt"), Path::new("b.txt"))
                .unwrap_err();

            assert!(taken.get() && retaken.get());
            assert!(
                matches!(&refused, MoveRefused::Taken { kept_beside: Some(beside) } if beside == "a copy.txt"),
                "{refused:?}"
            );
            assert_eq!(read(&root.path().join("a.txt")), "squatter");
            assert_eq!(read(&root.path().join("b.txt")), "theirs");
            assert_eq!(read(&root.path().join("a copy.txt")), "mine");
            assert_eq!(ino(&root.path().join("a copy.txt")), mine);
            assert_eq!(private_names(root.path()), Vec::<String>::new());
        }

        #[test]
        fn a_symlink_swapped_in_at_the_source_is_refused_as_special_and_put_back() {
            let _forced = hooks::force(Arm::Link);
            let (root, rooted, _) = fixture();
            let swapped = at(Point::MoveProbed, {
                let from = root.path().join("a.txt");
                move || {
                    fs::remove_file(&from)?;
                    std::os::unix::fs::symlink("target.txt", &from)
                }
            });

            let refused = rooted
                .move_entry(Path::new("a.txt"), Path::new("b.txt"))
                .unwrap_err();

            assert!(swapped.get());
            assert!(
                matches!(&refused, MoveRefused::Other(ChanError::SpecialFile { kind, .. }) if kind == "symlink"),
                "{refused:?}"
            );
            assert_eq!(
                fs::read_link(root.path().join("a.txt")).unwrap(),
                Path::new("target.txt")
            );
            assert!(fs::symlink_metadata(root.path().join("b.txt")).is_err());
            assert_eq!(private_names(root.path()), Vec::<String>::new());
        }

        #[test]
        fn put_back_onto_a_taken_name_keeps_the_entry_beside_it() {
            let _forced = hooks::force(Arm::Link);
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf(), 1024).unwrap();
            let notes = root.path().join("notes");
            fs::create_dir(&notes).unwrap();
            fs::write(notes.join("a.txt"), "mine").unwrap();
            let mine = ino(&notes.join("a.txt"));
            let hidden = rooted.move_aside(Path::new("notes/a.txt")).unwrap();
            fs::write(notes.join("a.txt"), "theirs").unwrap();

            let placed = rooted.put_back(&hidden, Path::new("notes/a.txt")).unwrap();

            assert_eq!(placed, PutBack::Beside("notes/a copy.txt".to_string()));
            assert_eq!(read(&notes.join("a.txt")), "theirs");
            assert_eq!(read(&notes.join("a copy.txt")), "mine");
            assert_eq!(ino(&notes.join("a copy.txt")), mine);
            assert_eq!(private_names(&notes), Vec::<String>::new());
        }
    }
}

/// Test-only pause between a rename's destination check and the rename that
/// commits it. A test installs a closure here to create the destination inside
/// that window, which is the race a check-then-rename loses; the closure runs
/// once, on the thread that set it.
#[cfg(test)]
mod rename_window {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn open() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// Test-only pause between a copy's last destination check and the rename
/// that publishes it. A test installs a closure here to create the
/// destination inside that window, which is the race a check-then-publish
/// loses; the closure runs once, on the thread that set it.
#[cfg(test)]
mod copy_window {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn open() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// The copy staged in private and published in a second step
/// (`copy_source`, `copy_folder`, `stage_copy`, `publish_staged_copy`).
#[cfg(test)]
mod staged_copy_tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn open(root: &Path, transfer_max_bytes: u64) -> RootedFs {
        RootedFs::open(root.to_path_buf(), transfer_max_bytes).unwrap()
    }

    /// A cancel that never answers yes.
    fn kept() -> bool {
        false
    }

    /// The folder that holds the last name of `to`, `""` for the root.
    fn folder_of(to: &str) -> &str {
        to.rsplit_once('/').map_or("", |(folder, _)| folder)
    }

    fn stage(rooted: &RootedFs, from: &str, to: &str) -> Result<StagedCopy> {
        let source = rooted.copy_source(from)?;
        let folder = rooted.copy_folder(folder_of(to))?;
        rooted.stage_copy(&source, &folder, to, &kept)
    }

    fn stage_and_publish(rooted: &RootedFs, from: &str, to: &str) -> Result<CopyOutcome> {
        rooted.publish_staged_copy(stage(rooted, from, to)?)
    }

    /// The names of the copy stages in `dir`.
    fn stages(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("chan-copy"))
            .collect()
    }

    /// The one copy stage in `dir`.
    fn the_stage(dir: &Path) -> PathBuf {
        let mut found = stages(dir);
        assert_eq!(found.len(), 1, "one stage in {}: {found:?}", dir.display());
        dir.join(found.remove(0))
    }

    /// Everything under `dir`, by its `/`-joined path below it: a file with
    /// its bytes, a folder as `None`.
    fn tree(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn walk(dir: &Path, below: &str, into: &mut BTreeMap<String, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let rel = if below.is_empty() {
                    name
                } else {
                    format!("{below}/{name}")
                };
                if entry.file_type().unwrap().is_dir() {
                    into.insert(rel.clone(), None);
                    walk(&entry.path(), &rel, into);
                } else {
                    into.insert(rel, Some(fs::read(entry.path()).unwrap()));
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(dir, "", &mut found);
        found
    }

    /// Whether `result` is the answer of a copy whose source or stage
    /// changed.
    fn changed<T>(result: &Result<T>) -> bool {
        matches!(
            result,
            Err(ChanError::WriteConflict {
                current_mtime_ns: None
            })
        )
    }

    /// Write `text` over the file at `path` in place, at the file's own
    /// length, and set its modification time an hour back: a write only the
    /// marks tell, whatever the clock's granularity.
    fn rewritten_at_its_length(path: &Path, text: &str) {
        use std::io::Write as _;
        let before = fs::metadata(path).unwrap();
        assert_eq!(before.len(), text.len() as u64, "{}", path.display());
        let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.set_modified(before.modified().unwrap() - std::time::Duration::from_secs(3600))
            .unwrap();
    }

    /// A file and a tree, staged and published, are what `copy` makes of
    /// them: the same bytes, the same folders (an empty one included), the
    /// same created list, and the same entries left out (control folders,
    /// write temporaries).
    #[test]
    fn a_staged_copy_publishes_what_copy_makes_of_a_file_and_a_tree() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1 << 20);
        let src = root.path().join("src");
        for folder in [
            "sub/deeper",
            "empty",
            ".git",
            ".chan",
            ".hg",
            ".chan-write-stage",
        ] {
            fs::create_dir_all(src.join(folder)).unwrap();
        }
        for (file, bytes) in [
            ("a.md", &b"alpha"[..]),
            ("sub/b.bin", &[0, 1, 2, 255][..]),
            ("sub/deeper/c.txt", &b""[..]),
            (".git/HEAD", &b"ref"[..]),
            (".chan/state", &b"state"[..]),
            (".hg/store", &b"store"[..]),
            (".chan-write-left", &b"temporary"[..]),
            (".chan-write-stage/inner", &b"temporary"[..]),
        ] {
            fs::write(src.join(file), bytes).unwrap();
        }
        fs::write(root.path().join("one.md"), "one").unwrap();
        for folder in ["by-copy", "staged"] {
            fs::create_dir(root.path().join(folder)).unwrap();
        }

        for (from, leaf) in [("src", "tree"), ("one.md", "one.md")] {
            let copied = rooted.copy(from, &format!("by-copy/{leaf}")).unwrap();
            let staged = stage_and_publish(&rooted, from, &format!("staged/{leaf}"))
                .unwrap_or_else(|error| {
                    panic!("{from}: the staged copy failed where copy made {copied:?}: {error:?}")
                });
            let expected: Vec<String> = copied
                .created
                .iter()
                .map(|path| path.replacen("by-copy/", "staged/", 1))
                .collect();
            assert_eq!(staged.created, expected, "{from}");
        }

        let staged = tree(&root.path().join("staged"));
        assert_eq!(staged, tree(&root.path().join("by-copy")));
        assert_eq!(
            staged.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "one.md",
                "tree",
                "tree/a.md",
                "tree/empty",
                "tree/sub",
                "tree/sub/b.bin",
                "tree/sub/deeper",
                "tree/sub/deeper/c.txt",
            ]
        );
    }

    /// Between the stage and the publication nothing has the destination's
    /// name, and the stage is one hidden directory beside it, under the
    /// name `copy` stages under.
    #[test]
    fn nothing_has_the_destination_name_until_the_publication() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.md"), "alpha").unwrap();
        fs::create_dir_all(root.path().join("src/sub")).unwrap();
        fs::write(root.path().join("src/sub/b.md"), "beta").unwrap();

        for (from, to, created) in [
            ("a.md", "a2.md", vec!["a2.md"]),
            ("src", "dst", vec!["dst/sub/b.md"]),
        ] {
            let staged = stage(&rooted, from, to).unwrap();
            assert!(
                fs::symlink_metadata(root.path().join(to)).is_err(),
                "{to} has its name before its publication"
            );
            let name = the_stage(root.path())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert!(name.starts_with(&format!(".{to}.chan-copy-")), "{name}");
            assert_eq!(staged.destination(), to);
            assert_eq!(staged.created(), created);
            let published = rooted.publish_staged_copy(staged).unwrap();
            assert_eq!(published.created, created);
            assert!(stages(root.path()).is_empty(), "{from}");
        }
        assert_eq!(
            fs::read_to_string(root.path().join("a2.md")).unwrap(),
            "alpha"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("dst/sub/b.md")).unwrap(),
            "beta"
        );
    }

    /// A folder to copy into that does not exist is `NotFound` naming it,
    /// with nothing made anywhere; the root opens as `""`.
    #[test]
    fn a_staged_copy_into_a_missing_folder_is_not_found_and_makes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.md"), "alpha").unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/b.md"), "beta").unwrap();
        let before = tree(root.path());

        for missing in ["missing", "missing/deeper", "src/missing"] {
            let refused = rooted.copy_folder(missing);
            assert!(
                matches!(&refused, Err(ChanError::NotFound(message))
                    if *message == format!("not found: {missing}")),
                "{missing}: {refused:?}"
            );
            assert_eq!(tree(root.path()), before, "{missing}");
        }
        for (root_spelling, folder) in [("", ""), ("/", ""), ("src", "src")] {
            assert_eq!(
                rooted.copy_folder(root_spelling).unwrap().path(),
                folder,
                "{root_spelling:?}"
            );
        }
    }

    /// A staged copy is `Send`, `Sync` and `'static`, as its source record
    /// and its folder are: one moved to another thread publishes there, one
    /// dropped there takes its stage away, and `discard` removes the stage
    /// and answers a removal that fails.
    #[test]
    fn a_staged_copy_moves_between_threads_and_its_drop_and_discard_remove_its_stage() {
        fn owned<T: Send + Sync + 'static>() {}
        owned::<StagedCopy>();
        owned::<CopySource>();
        owned::<CopyFolder>();

        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.md"), "alpha").unwrap();

        let staged = stage(&rooted, "a.md", "b.md").unwrap();
        let shared = &rooted;
        let published = std::thread::scope(|scope| {
            scope
                .spawn(move || shared.publish_staged_copy(staged))
                .join()
                .unwrap()
        })
        .unwrap();
        assert_eq!(published.created, ["b.md"]);
        assert_eq!(
            fs::read_to_string(root.path().join("b.md")).unwrap(),
            "alpha"
        );

        let staged = stage(&rooted, "a.md", "c.md").unwrap();
        the_stage(root.path());
        std::thread::spawn(move || drop(staged)).join().unwrap();
        assert!(
            stages(root.path()).is_empty(),
            "a dropped staged copy left its stage"
        );
        assert!(!root.path().join("c.md").exists());

        let staged = stage(&rooted, "a.md", "d.md").unwrap();
        staged.discard().unwrap();
        assert!(stages(root.path()).is_empty(), "a discard left its stage");
        assert!(!root.path().join("d.md").exists());

        // A file put at the stage's name, which a removal of the stage tree
        // does not take.
        let staged = stage(&rooted, "a.md", "e.md").unwrap();
        let stage = the_stage(root.path());
        fs::rename(&stage, root.path().join("aside")).unwrap();
        fs::write(&stage, "not a stage").unwrap();
        let discarded = staged.discard();
        assert!(
            matches!(&discarded, Err(ChanError::Io(message))
                if message.starts_with("failed to remove temporary copy")),
            "{discarded:?}"
        );
        assert_eq!(fs::read_to_string(&stage).unwrap(), "not a stage");
    }

    /// The cancel is asked before each file and with each chunk; a yes at
    /// any of those asks ends the copy as cancelled, with no stage and
    /// nothing at the destination.
    #[test]
    fn a_cancelled_staged_copy_leaves_no_stage_and_nothing_at_the_destination() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1 << 20);
        let chunk = crate::workspace::BINARY_STREAM_CHUNK_SIZE;
        fs::write(root.path().join("big.bin"), vec![7u8; chunk * 2 + 1]).unwrap();
        fs::create_dir(root.path().join("two")).unwrap();
        fs::write(root.path().join("two/a.txt"), "a").unwrap();
        fs::write(root.path().join("two/b.txt"), "b").unwrap();
        let folder = rooted.copy_folder("").unwrap();

        // Two files of one chunk each are asked four times, and a file of
        // three chunks four times: once before each file, once per chunk.
        for (from, to, yes_at, asks, case) in [
            ("two", "two-copy", Some(1), 1, "before the first file"),
            ("two", "two-copy", Some(3), 3, "between two files"),
            ("big.bin", "big-copy.bin", Some(3), 3, "inside a file"),
            ("two", "two-copy", None, 4, "never"),
            ("big.bin", "big-copy.bin", None, 4, "never"),
        ] {
            let asked = Cell::new(0);
            let cancelled = || {
                asked.set(asked.get() + 1);
                yes_at.is_some_and(|at| asked.get() >= at)
            };
            let source = rooted.copy_source(from).unwrap();
            let result = rooted.stage_copy(&source, &folder, to, &cancelled);
            assert_eq!(asked.get(), asks, "{from}, {case}");
            match yes_at {
                Some(_) => assert!(
                    matches!(result, Err(ChanError::Cancelled)),
                    "{from}, {case}: {result:?}"
                ),
                None => result.unwrap().discard().unwrap(),
            }
            assert!(stages(root.path()).is_empty(), "{from}, {case}");
            assert!(!root.path().join(to).exists(), "{from}, {case}");
        }
    }

    /// A source file written while the copy reads it, after the marks of
    /// its handle are read and before its first byte is, longer or shorter:
    /// the copy changed, with no stage and nothing at the destination.
    #[test]
    fn a_source_file_written_while_it_is_read_is_a_changed_copy() {
        // Longer, the read of the length frozen at the open ends cleanly and
        // only the marks tell the write; shorter, the read ends early with
        // its own error, and the marks still tell the write.
        for (case, written) in [("longer", "alpha, written longer"), ("shorter", "a")] {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            let source = root.path().join("a.txt");
            fs::write(&source, "alpha").unwrap();
            let wrote = Arc::new(AtomicBool::new(false));
            let _hook = staged_copy_hooks::while_reading(&source, {
                let (source, wrote) = (source.clone(), Arc::clone(&wrote));
                move || {
                    fs::write(source, written).unwrap();
                    wrote.store(true, Ordering::SeqCst);
                }
            });

            let refused = stage(&rooted, "a.txt", "b.txt");

            assert!(
                wrote.load(Ordering::SeqCst),
                "{case}: the other writer never wrote"
            );
            assert!(changed(&refused), "{case}: {refused:?}");
            assert!(!root.path().join("b.txt").exists(), "{case}");
            assert!(stages(root.path()).is_empty(), "{case}");
        }
    }

    /// After the seal: a file written (to another length, or at its length
    /// with its time set apart), added or removed under a copied folder, or
    /// a copied file written. The publication finds the source changed and
    /// publishes nothing, and the stage is gone.
    #[test]
    fn a_source_changed_after_the_seal_publishes_nothing() {
        for change in [
            "a file written",
            "a file written at its length",
            "a file added",
            "a file removed",
            "the file written",
        ] {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            let src = root.path().join("src");
            fs::create_dir_all(src.join("sub")).unwrap();
            fs::write(src.join("a.txt"), "alpha").unwrap();
            fs::write(src.join("sub/b.txt"), "beta").unwrap();
            fs::write(root.path().join("one.txt"), "one").unwrap();
            let (from, to) = match change {
                "the file written" => ("one.txt", "one-copy.txt"),
                _ => ("src", "dst"),
            };
            let staged = stage(&rooted, from, to).unwrap();

            match change {
                "a file written" => fs::write(src.join("a.txt"), "alpha, written").unwrap(),
                "a file written at its length" => {
                    rewritten_at_its_length(&src.join("a.txt"), "omega")
                }
                "a file added" => fs::write(src.join("sub/new.txt"), "new").unwrap(),
                "a file removed" => fs::remove_file(src.join("sub/b.txt")).unwrap(),
                _ => fs::write(root.path().join("one.txt"), "one, written").unwrap(),
            }
            let refused = rooted.publish_staged_copy(staged);

            assert!(changed(&refused), "{change}: {refused:?}");
            assert!(!root.path().join(to).exists(), "{change}");
            assert!(stages(root.path()).is_empty(), "{change}");
        }
    }

    /// The source not what its record says by the time of the stage: a file
    /// replaced by another file of the same length, a folder by another
    /// folder that holds the same file, the recorded file written in place
    /// (to another length, or at its length with its time set apart), a
    /// folder where a file was recorded and a file where a folder was. The
    /// copy changed, with no stage and nothing at the destination.
    #[test]
    fn a_source_replaced_after_its_record_is_a_changed_copy() {
        for change in [
            "a file replaced",
            "a folder replaced",
            "the file written",
            "the file written at its length",
            "a folder where the file was",
            "a file where the folder was",
        ] {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            let file = root.path().join("a.txt");
            let folder = root.path().join("src");
            fs::write(&file, "alpha").unwrap();
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("a.txt"), "alpha").unwrap();
            let (from, to) = match change {
                "a folder replaced" | "a file where the folder was" => ("src", "src-copy"),
                _ => ("a.txt", "a-copy.txt"),
            };
            let source = rooted.copy_source(from).unwrap();
            assert_eq!(source.path(), from);
            assert_eq!(source.is_folder(), from == "src", "{change}");

            match change {
                "a file replaced" => {
                    fs::write(root.path().join("other.txt"), "omega").unwrap();
                    fs::rename(root.path().join("other.txt"), &file).unwrap();
                }
                "a folder replaced" => {
                    fs::rename(&folder, root.path().join("src-old")).unwrap();
                    fs::create_dir(&folder).unwrap();
                    fs::write(folder.join("a.txt"), "alpha").unwrap();
                }
                "the file written" => fs::write(&file, "alpha, written").unwrap(),
                "the file written at its length" => rewritten_at_its_length(&file, "omega"),
                "a folder where the file was" => {
                    fs::remove_file(&file).unwrap();
                    fs::create_dir(&file).unwrap();
                }
                _ => {
                    fs::remove_dir_all(&folder).unwrap();
                    fs::write(&folder, "alpha").unwrap();
                }
            }
            let into = rooted.copy_folder("").unwrap();
            let refused = rooted.stage_copy(&source, &into, to, &kept);

            assert!(changed(&refused), "{change}: {refused:?}");
            assert!(!root.path().join(to).exists(), "{change}");
            assert!(stages(root.path()).is_empty(), "{change}");
        }
    }

    /// The stage changed after its seal: a file written in it (to another
    /// length, or at its length with its time set apart), a file added, the
    /// stage removed, or (Unix) a symlink put in it. The publication finds
    /// it changed and publishes nothing, and no stage is left.
    #[test]
    fn a_stage_changed_after_its_seal_publishes_nothing() {
        let mut changes = vec![
            "a file written",
            "a file written at its length",
            "a file added",
            "the stage removed",
        ];
        if cfg!(unix) {
            changes.push("a symlink put in it");
        }
        for change in changes {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            fs::create_dir_all(root.path().join("src/sub")).unwrap();
            fs::write(root.path().join("src/a.txt"), "alpha").unwrap();
            fs::write(root.path().join("src/sub/b.txt"), "beta").unwrap();
            let staged = stage(&rooted, "src", "dst").unwrap();
            let stage = the_stage(root.path());

            match change {
                "a file written" => fs::write(stage.join("a.txt"), "alpha, in the stage").unwrap(),
                "a file written at its length" => {
                    rewritten_at_its_length(&stage.join("a.txt"), "omega")
                }
                "a file added" => fs::write(stage.join("sub/new.txt"), "new").unwrap(),
                "the stage removed" => fs::remove_dir_all(&stage).unwrap(),
                _ => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink("a.txt", stage.join("link")).unwrap();
                }
            }
            let refused = rooted.publish_staged_copy(staged);

            assert!(changed(&refused), "{change}: {refused:?}");
            assert!(!root.path().join("dst").exists(), "{change}");
            assert!(stages(root.path()).is_empty(), "{change}");
        }
    }

    /// A staged file whose bytes another writer changes between its write
    /// and its read back is an `Io` error naming the file, with no stage
    /// and nothing at the destination.
    #[test]
    fn a_staged_file_that_does_not_read_back_as_its_bytes_is_an_io_error() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.txt"), "alpha").unwrap();
        let wrote = Arc::new(AtomicBool::new(false));
        let _hook = staged_copy_hooks::before_readback(&root.path().join("b.txt"), {
            let (root, wrote) = (root.path().to_path_buf(), Arc::clone(&wrote));
            move || {
                fs::write(the_stage(&root).join("b.txt"), "omega").unwrap();
                wrote.store(true, Ordering::SeqCst);
            }
        });

        let refused = stage(&rooted, "a.txt", "b.txt");

        assert!(wrote.load(Ordering::SeqCst), "the other writer never wrote");
        assert!(
            matches!(&refused, Err(ChanError::Io(message))
                if message == "the staged copy of b.txt does not read back as the bytes copied"),
            "{refused:?}"
        );
        assert!(!root.path().join("b.txt").exists());
        assert!(stages(root.path()).is_empty());
    }

    /// Through the durability seam: the temporary of each staged file is
    /// synced, so is each folder of the stage, an empty one included, the
    /// stage's top last, after every folder made in it (a top that holds
    /// only folders, which no file's write syncs, included); and the
    /// destination's folder is synced after the publication of a tree and of
    /// a file, once the name is taken.
    ///
    /// Unix only: the durability seam, `durability_hooks`, is compiled for
    /// Unix alone.
    #[cfg(unix)]
    #[test]
    fn a_staged_copy_syncs_its_files_its_stage_folders_and_the_destination_folder() {
        use crate::fs_ops::durability_hooks::{self, node, Op};
        use std::sync::Mutex;

        let seen = Arc::new(Mutex::new(Vec::<Op>::new()));
        let _observer = durability_hooks::observe({
            let seen = Arc::clone(&seen);
            move |op| {
                seen.lock().unwrap().push(op.clone());
                Ok(())
            }
        });
        let take = || std::mem::take(&mut *seen.lock().unwrap());
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::create_dir_all(root.path().join("src/sub")).unwrap();
        fs::create_dir(root.path().join("src/empty")).unwrap();
        fs::write(root.path().join("src/a.txt"), "alpha").unwrap();
        fs::write(root.path().join("src/sub/b.txt"), "beta").unwrap();
        fs::create_dir_all(root.path().join("folders/x")).unwrap();
        fs::create_dir_all(root.path().join("folders/y")).unwrap();
        fs::write(root.path().join("folders/x/f.txt"), "f").unwrap();
        fs::write(root.path().join("folders/y/g.txt"), "g").unwrap();
        fs::write(root.path().join("one.txt"), "one").unwrap();
        let out = root.path().join("out");
        fs::create_dir(&out).unwrap();
        let folder = node(&out).unwrap();

        for (from, leaf, files, folders) in [
            (
                "src",
                "tree",
                vec!["a.txt", "sub/b.txt"],
                vec!["sub", "empty"],
            ),
            (
                "folders",
                "folders",
                vec!["x/f.txt", "y/g.txt"],
                vec!["x", "y"],
            ),
            ("one.txt", "one.txt", vec!["one.txt"], vec![]),
        ] {
            take();
            let to = format!("out/{leaf}");
            let staged = stage(&rooted, from, &to).unwrap();
            let stage = the_stage(&out);
            let staging = take();
            for file in files {
                let synced = Op::SyncFile(node(&stage.join(file)).unwrap());
                assert!(
                    staging.contains(&synced),
                    "{from}: the temporary of {file} was not synced"
                );
            }
            let last_sync = |path: &Path| {
                let synced = Op::SyncDir(node(path).unwrap());
                staging.iter().rposition(|op| *op == synced)
            };
            let top = last_sync(&stage);
            assert!(top.is_some(), "{from}: the stage's top was not synced");
            for inner in folders {
                let synced = last_sync(&stage.join(inner));
                assert!(
                    synced.is_some(),
                    "{from}: the stage folder {inner:?} was not synced"
                );
                assert!(
                    synced < top,
                    "{from}: the stage's top was synced before the folder {inner:?} made in it"
                );
            }

            let at_the_name = Arc::new(Mutex::new(None));
            let _hook = staged_copy_hooks::after_named(&root.path().join(&to), {
                let (seen, at_the_name) = (Arc::clone(&seen), Arc::clone(&at_the_name));
                let destination = root.path().join(&to);
                move || {
                    let synced = seen.lock().unwrap().contains(&Op::SyncDir(folder));
                    *at_the_name.lock().unwrap() = Some((destination.exists(), synced));
                }
            });
            rooted.publish_staged_copy(staged).unwrap();
            assert_eq!(
                *at_the_name.lock().unwrap(),
                Some((true, false)),
                "{from}: at the name, the destination there and its folder not yet synced"
            );
            assert!(
                take().contains(&Op::SyncDir(folder)),
                "{from}: the destination's folder was not synced after the publication"
            );
        }
    }

    /// A destination name another writer takes after the stage, a file for
    /// a file and an empty folder for a tree (which a replacing rename of a
    /// folder would take): the publication keeps that writer's entry, as it
    /// was, and is `PathAlreadyExists`, and the stage is gone.
    #[test]
    fn a_destination_name_taken_after_the_stage_is_kept() {
        for (from, to, taker) in [
            ("a.txt", "out/b.txt", Some(&b"theirs"[..])),
            ("src", "out/dst", None),
        ] {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            fs::write(root.path().join("a.txt"), "alpha").unwrap();
            fs::create_dir(root.path().join("src")).unwrap();
            fs::write(root.path().join("src/inner.txt"), "inner").unwrap();
            fs::create_dir(root.path().join("out")).unwrap();
            let staged = stage(&rooted, from, to).unwrap();

            match taker {
                Some(bytes) => fs::write(root.path().join(to), bytes).unwrap(),
                None => fs::create_dir(root.path().join(to)).unwrap(),
            }
            let refused = rooted.publish_staged_copy(staged);

            assert!(
                matches!(&refused, Err(ChanError::PathAlreadyExists(path)) if path == to),
                "{from}: {refused:?}"
            );
            let leaf = to.trim_start_matches("out/").to_string();
            assert_eq!(
                tree(&root.path().join("out")),
                BTreeMap::from([(leaf, taker.map(<[u8]>::to_vec))]),
                "{from}"
            );
        }
    }

    /// The destination's folder renamed aside after the stage, and another
    /// folder put at its path: the publication is the write conflict and
    /// publishes in neither folder, and the stage, which moved with its
    /// folder, is removed through the folder's handle.
    ///
    /// Unix only: on Windows the staged copy's handle of the folder, which
    /// does not share delete, refuses the rename.
    #[cfg(unix)]
    #[test]
    fn a_destination_folder_moved_after_the_stage_publishes_in_neither_folder() {
        for (from, leaf) in [("a.txt", "b.txt"), ("src", "dst")] {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            fs::write(root.path().join("a.txt"), "alpha").unwrap();
            fs::create_dir(root.path().join("src")).unwrap();
            fs::write(root.path().join("src/inner.txt"), "inner").unwrap();
            fs::create_dir(root.path().join("out")).unwrap();
            let staged = stage(&rooted, from, &format!("out/{leaf}")).unwrap();

            fs::rename(root.path().join("out"), root.path().join("aside")).unwrap();
            fs::create_dir(root.path().join("out")).unwrap();
            let refused = rooted.publish_staged_copy(staged);

            assert!(changed(&refused), "{from}: {refused:?}");
            assert!(tree(&root.path().join("out")).is_empty(), "{from}");
            assert!(tree(&root.path().join("aside")).is_empty(), "{from}");
        }
    }

    /// The budget and the UTF-8 refusals of `copy` are the staged copy's,
    /// error for error, and leave no stage and no destination.
    #[test]
    fn a_staged_copy_refuses_over_the_budget_and_non_utf8_text_as_copy_does() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 16);
        fs::write(root.path().join("big.bin"), [b'x'; 17]).unwrap();
        fs::create_dir(root.path().join("tree")).unwrap();
        fs::write(root.path().join("tree/big.bin"), [b'x'; 17]).unwrap();
        fs::write(root.path().join("blob.bin"), b"\xff\xfe not text").unwrap();
        fs::create_dir(root.path().join("text")).unwrap();
        fs::write(root.path().join("text/inner.md"), b"\xff\xfe not text").unwrap();
        fs::create_dir(root.path().join("out")).unwrap();

        for (from, leaf) in [
            ("big.bin", "big.bin"),
            ("tree", "tree"),
            ("blob.bin", "note.md"),
            ("text", "text"),
        ] {
            let to = format!("out/{leaf}");
            let copied = rooted.copy(from, &to).unwrap_err();
            let staged = match stage(&rooted, from, &to) {
                Err(staged) => staged,
                Ok(staged) => {
                    panic!("{from}: staged where copy refused with {copied:?}: {staged:?}")
                }
            };
            assert!(
                matches!(
                    (&copied, &staged),
                    (
                        ChanError::WriteTooLarge { .. },
                        ChanError::WriteTooLarge { .. }
                    ) | (
                        ChanError::NonUtf8EditableText(_),
                        ChanError::NonUtf8EditableText(_)
                    )
                ),
                "{from}: copy={copied:?} staged={staged:?}"
            );
            assert_eq!(staged.to_string(), copied.to_string(), "{from}");
            assert!(tree(&root.path().join("out")).is_empty(), "{from}");
        }
    }

    /// Nine copies, files and a tree, staged through one `CopyFolder` hold
    /// one descriptor of the folder between them, as many as one staged
    /// copy holds, and none once the folder and the copies are gone. The
    /// descriptors are counted as chan-server's descriptor tests count
    /// them, by the links of `/proc/self/fd`, so this runs on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn copies_staged_through_one_folder_hold_one_descriptor_of_it() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        for n in 0..8 {
            fs::write(root.path().join(format!("f{n}.txt")), format!("{n}")).unwrap();
        }
        fs::create_dir_all(root.path().join("src/sub")).unwrap();
        fs::write(root.path().join("src/a.txt"), "alpha").unwrap();
        fs::write(root.path().join("src/sub/b.txt"), "beta").unwrap();
        fs::create_dir(root.path().join("out")).unwrap();
        let out = root.path().join("out").canonicalize().unwrap();
        let held = || {
            fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(std::result::Result::ok)
                .filter_map(|fd| fs::read_link(fd.path()).ok())
                .filter(|target| *target == out)
                .count()
        };
        let staged_into = |folder: &CopyFolder, from: &str, to: &str| {
            let source = rooted.copy_source(from).unwrap();
            rooted.stage_copy(&source, folder, to, &kept).unwrap()
        };
        assert_eq!(held(), 0);

        let folder = rooted.copy_folder("out").unwrap();
        assert_eq!(folder.path(), "out");
        assert_eq!(held(), 1, "the folder");
        let mut staged = vec![staged_into(&folder, "f0.txt", "out/f0.txt")];
        assert_eq!(held(), 1, "one staged copy");
        for n in 1..8 {
            staged.push(staged_into(
                &folder,
                &format!("f{n}.txt"),
                &format!("out/f{n}.txt"),
            ));
        }
        staged.push(staged_into(&folder, "src", "out/tree"));
        assert_eq!(stages(&out).len(), 9);
        assert_eq!(held(), 1, "nine staged copies");
        drop(folder);
        assert_eq!(held(), 1, "the staged copies keep the folder's handle");
        drop(staged);
        assert_eq!(held(), 0, "a descriptor of the folder outlived its copies");
        assert!(stages(&out).is_empty());
    }

    /// A destination whose name another folder holds than the one the copy
    /// is staged into, the root, another folder or one below it, is refused
    /// before anything is read or made.
    #[test]
    fn a_destination_another_folder_holds_is_refused_before_anything_is_read() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        let source = root.path().join("a.txt");
        fs::write(&source, "alpha").unwrap();
        for folder in ["out/sub", "elsewhere"] {
            fs::create_dir_all(root.path().join(folder)).unwrap();
        }
        let read = Arc::new(AtomicBool::new(false));
        let _hook = staged_copy_hooks::while_reading(&source, {
            let read = Arc::clone(&read);
            move || read.store(true, Ordering::SeqCst)
        });
        let before = tree(root.path());
        let folder = rooted.copy_folder("out").unwrap();
        let record = rooted.copy_source("a.txt").unwrap();

        for to in ["a-copy.txt", "elsewhere/a.txt", "out/sub/a.txt"] {
            let asked = Cell::new(0);
            let cancelled = || {
                asked.set(asked.get() + 1);
                false
            };
            let refused = rooted.stage_copy(&record, &folder, to, &cancelled);
            assert!(
                matches!(refused, Err(ChanError::PathEscape)),
                "{to}: {refused:?}"
            );
            assert_eq!(asked.get(), 0, "{to}");
            assert!(!read.load(Ordering::SeqCst), "{to}: the source was read");
            assert_eq!(tree(root.path()), before, "{to}");
        }
    }

    /// `copy_source` refuses a symlink and a special file as `copy` refuses
    /// them, naming the kind and the path.
    ///
    /// Unix only, as the crate's other symlink tests: a symlink needs a
    /// privilege on Windows, and a FIFO is made by `mkfifo`.
    #[cfg(unix)]
    #[test]
    fn copy_source_refuses_a_symlink_and_a_special_file() {
        use std::os::unix::ffi::OsStrExt as _;

        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.txt"), "alpha").unwrap();
        std::os::unix::fs::symlink("a.txt", root.path().join("link")).unwrap();
        let fifo = std::ffi::CString::new(root.path().join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a NUL-terminated string that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        for (from, kind) in [("link", "symlink"), ("pipe", "fifo")] {
            let refused = rooted.copy_source(from);
            assert!(
                matches!(&refused, Err(ChanError::SpecialFile { kind: found, path })
                    if found == kind && *path == root.path().join(from)),
                "{from}: {refused:?}"
            );
        }
    }

    /// A staged copy onto a taken name is `PathAlreadyExists`, and one into
    /// its own source `DestinationInsideSource`, that refusal coming before
    /// the taken name's: nothing is read and nothing is made.
    #[test]
    fn a_staged_copy_onto_a_taken_name_or_into_its_source_is_refused_and_makes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.txt"), "alpha").unwrap();
        fs::write(root.path().join("b.txt"), "beta").unwrap();
        fs::create_dir_all(root.path().join("src/inner")).unwrap();
        fs::write(root.path().join("src/a.txt"), "alpha").unwrap();
        fs::write(root.path().join("src/inner/copy"), "taken").unwrap();
        let before = tree(root.path());

        // The taken destination inside the source comes before the free
        // one: a copy into its source whose destination is free, staged,
        // would read its own stage without end.
        for (from, to, refusal) in [
            ("a.txt", "b.txt", "a taken name"),
            ("src", "src/inner/copy", "into its source, the name taken"),
            ("src", "src/inner/fresh", "into its source"),
        ] {
            let asked = Cell::new(0);
            let cancelled = || {
                asked.set(asked.get() + 1);
                false
            };
            let source = rooted.copy_source(from).unwrap();
            let folder = rooted.copy_folder(folder_of(to)).unwrap();
            let refused = rooted.stage_copy(&source, &folder, to, &cancelled);
            match refusal {
                "a taken name" => assert!(
                    matches!(&refused, Err(ChanError::PathAlreadyExists(path)) if path == to),
                    "{refusal}: {refused:?}"
                ),
                _ => assert!(
                    matches!(&refused, Err(ChanError::DestinationInsideSource(path)) if path == to),
                    "{refusal}: {refused:?}"
                ),
            }
            assert_eq!(asked.get(), 0, "{refusal}");
            assert_eq!(tree(root.path()), before, "{refusal}");
        }
    }

    /// An entry that goes between its folder's listing and its look: a
    /// folder of the source's top, removed while the copy reads a file of
    /// another, and a file of the top, removed while the copy reads
    /// another. Whichever is read first removes the rest, so the listing's
    /// order does not matter. Each is the copy changed, with no stage.
    ///
    /// Linux only: there a listing this small is read whole by its first
    /// `getdents`, so a name removed after the listing began is still
    /// listed. Other platforms' listings are not known to do so.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_entry_gone_between_its_listing_and_its_look_is_a_changed_copy() {
        for (case, entries) in [
            ("folders", ["x/f.txt", "y/f.txt", "z/f.txt"]),
            ("files", ["x.txt", "y.txt", "z.txt"]),
        ] {
            let root = tempfile::tempdir().unwrap();
            let rooted = open(root.path(), 1024);
            let src = root.path().join("src");
            let tops: Vec<PathBuf> = entries
                .iter()
                .map(|entry| src.join(entry.split('/').next().unwrap()))
                .collect();
            for entry in entries {
                let path = src.join(entry);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "bytes").unwrap();
            }
            let removed = Arc::new(AtomicBool::new(false));
            let _hooks: Vec<_> = entries
                .iter()
                .zip(&tops)
                .map(|(entry, mine)| {
                    let others: Vec<PathBuf> =
                        tops.iter().filter(|top| *top != mine).cloned().collect();
                    let removed = Arc::clone(&removed);
                    staged_copy_hooks::while_reading(&src.join(entry), move || {
                        for other in others {
                            if other.is_dir() {
                                fs::remove_dir_all(other).unwrap();
                            } else {
                                fs::remove_file(other).unwrap();
                            }
                        }
                        removed.store(true, Ordering::SeqCst);
                    })
                })
                .collect();

            let refused = stage(&rooted, "src", "dst");

            assert!(
                removed.load(Ordering::SeqCst),
                "{case}: nothing was removed"
            );
            assert!(changed(&refused), "{case}: {refused:?}");
            assert!(!root.path().join("dst").exists(), "{case}");
            assert!(stages(root.path()).is_empty(), "{case}");
        }
    }

    /// The root renamed away before the publication: the root's error, and
    /// nothing published in the moved root, nor a stage left there. The root
    /// renamed away once the name is taken: the root's error, with the copy
    /// at its name in the moved root.
    ///
    /// Unix only, as the crate's other tests that rename an open root:
    /// Windows refuses that rename.
    #[cfg(unix)]
    #[test]
    fn a_root_lost_before_or_during_the_publication_is_the_root_error() {
        for case in ["before the publication", "once the name is taken"] {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join("root");
            let moved = parent.path().join("moved");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("a.txt"), "alpha").unwrap();
            let rooted = open(&root, 1024);
            let staged = stage(&rooted, "a.txt", "b.txt").unwrap();

            let _hook = match case {
                "before the publication" => {
                    fs::rename(&root, &moved).unwrap();
                    None
                }
                _ => Some(staged_copy_hooks::after_named(&root.join("b.txt"), {
                    let (root, moved) = (root.clone(), moved.clone());
                    move || fs::rename(root, moved).unwrap()
                })),
            };
            let refused = rooted.publish_staged_copy(staged);

            assert!(
                matches!(&refused, Err(ChanError::WorkspaceRootMissing(path)) if *path == root),
                "{case}: {refused:?}"
            );
            match case {
                "before the publication" => {
                    assert!(!moved.join("b.txt").exists(), "{case}: published");
                }
                _ => assert_eq!(
                    fs::read_to_string(moved.join("b.txt")).unwrap(),
                    "alpha",
                    "{case}"
                ),
            }
            assert!(stages(&moved).is_empty(), "{case}");
        }
    }

    /// The folder removed after `copy_folder` opened it: the stage's `mkdir`
    /// through the held handle answers `NotFound`, and nothing is made.
    ///
    /// Linux only: that answer of a `mkdirat` into a removed directory is
    /// Linux's, and is not known for other platforms here (Windows refuses
    /// the removal while the handle is held).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_removed_after_it_was_opened_is_not_found_at_the_stage() {
        let root = tempfile::tempdir().unwrap();
        let rooted = open(root.path(), 1024);
        fs::write(root.path().join("a.txt"), "alpha").unwrap();
        fs::create_dir(root.path().join("out")).unwrap();
        let folder = rooted.copy_folder("out").unwrap();
        fs::remove_dir(root.path().join("out")).unwrap();
        let before = tree(root.path());

        let source = rooted.copy_source("a.txt").unwrap();
        let refused = rooted.stage_copy(&source, &folder, "out/b.txt", &kept);

        assert!(
            matches!(&refused, Err(ChanError::NotFound(_))),
            "{refused:?}"
        );
        assert_eq!(tree(root.path()), before);
    }
}

/// Test-only step in `create_dir_new` after its look at the leaf and before
/// it makes the folders above it. A test installs a closure here to put an
/// entry on the way, after the look found the leaf free; the closure runs
/// once, on the thread that set it.
#[cfg(test)]
mod parents_window {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn open() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// Test-only marker at the exclusive claim in `create_text_new`. A test
/// installs a closure here to learn whether a create reached the claim, which
/// is how it tells a preflight that refused first from one that ran after the
/// name was already taken; the closure runs once, on the thread that set it.
/// Unix-only, like the tests that use it: they rename an open root away,
/// which Windows refuses.
#[cfg(all(test, unix))]
mod create_claim {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn reached() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

#[cfg(all(test, unix))]
mod create_text_new_tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn entries(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out: Vec<_> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_root_renamed_away_is_missing_and_gains_nothing_at_the_old_path() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs");
        let old = parent.path().join("ws-old");
        std::fs::rename(&root, &old).expect("rename root away");

        let result = fs.create_text_new("sub/new.md", "");
        assert!(
            matches!(result, Err(ChanError::WorkspaceRootMissing(_))),
            "a root renamed away must answer missing: {result:?}"
        );
        assert_eq!(
            entries(&old),
            Vec::<std::path::PathBuf>::new(),
            "nothing may be created at the root's old location"
        );
    }

    #[test]
    fn the_root_check_runs_before_the_name_is_claimed() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs");
        std::fs::rename(&root, parent.path().join("ws-old")).expect("rename root away");
        let claimed = Rc::new(Cell::new(false));
        let flag = Rc::clone(&claimed);
        create_claim::set(move || flag.set(true));
        let published = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _publish = judged_publish_hooks::set(&root.join("other.md"), {
            let published = std::sync::Arc::clone(&published);
            move || published.store(true, std::sync::atomic::Ordering::SeqCst)
        });

        // An empty create claims the name; content is published instead.
        let empty = fs.create_text_new("new.md", "");
        let content = fs.create_text_new("other.md", "content");
        for result in [empty, content] {
            assert!(
                matches!(result, Err(ChanError::WorkspaceRootMissing(_))),
                "{result:?}"
            );
        }
        assert!(
            !claimed.get(),
            "the root check must refuse before the exclusive claim runs"
        );
        assert!(
            !published.load(std::sync::atomic::Ordering::SeqCst),
            "the root check must refuse before the content is published"
        );
    }

    /// The claim goes through the root handle, which reaches the tree
    /// wherever it was moved: an empty file made after the root path stopped
    /// naming that tree is not reported as made.
    #[test]
    fn an_empty_create_whose_root_moves_away_at_its_claim_answers_the_root_missing() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs");
        let old = parent.path().join("ws-old");
        let claimed = Rc::new(Cell::new(false));
        create_claim::set({
            let (claimed, root, old) = (Rc::clone(&claimed), root.clone(), old.clone());
            move || {
                claimed.set(true);
                std::fs::rename(root, old).expect("rename root away");
            }
        });

        let result = fs.create_text_new("new.md", "");

        assert!(claimed.get(), "the create must reach its claim");
        assert!(
            matches!(result, Err(ChanError::WorkspaceRootMissing(_))),
            "a create whose root moved away before its claim must answer missing: {result:?}"
        );
        assert_eq!(
            entries(&old),
            vec![old.join("new.md")],
            "the claim went through the moved tree, so only the answer can tell"
        );
    }

    #[test]
    fn a_parent_symlink_escaping_the_root_is_a_symlink_escape() {
        let root = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), root.path().join("link"))
            .expect("symlink out of the root");
        let fs = RootedFs::open(root.path().to_path_buf(), 1 << 20).expect("open rooted fs");

        let result = fs.create_text_new("link/new.md", "content");
        assert!(
            matches!(result, Err(ChanError::SymlinkEscape(_))),
            "a parent escaping the root must be a symlink escape: {result:?}"
        );
        assert_eq!(entries(outside.path()), Vec::<std::path::PathBuf>::new());
    }
}

#[cfg(test)]
mod root_availability_tests {
    use super::*;

    fn fs_at(root: &std::path::Path) -> RootedFs {
        RootedFs::open(root.to_path_buf(), 1 << 20).expect("open rooted fs")
    }

    #[cfg(unix)]
    #[test]
    fn transport_errnos_are_not_not_found() {
        // The whole point of the split: a dead network mount answers one of
        // these, and reading any of them as "the file is gone" is what told an
        // editor its file had been deleted while the mount was merely stalled.
        for errno in [
            libc::ENOTCONN,
            libc::ESTALE,
            libc::EIO,
            libc::EHOSTDOWN,
            libc::ETIMEDOUT,
        ] {
            let error = std::io::Error::from_raw_os_error(errno);
            assert!(
                is_transport_error(&error),
                "errno {errno} must be transport"
            );
            assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        }
        assert!(!is_transport_error(&std::io::Error::from_raw_os_error(
            libc::ENOENT
        )));
        assert!(!is_transport_error(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        #[cfg(target_os = "linux")]
        assert!(is_transport_error(&std::io::Error::from_raw_os_error(
            libc::EREMOTEIO
        )));
    }

    #[cfg(unix)]
    #[test]
    fn root_error_separates_absent_from_unreachable() {
        let path = std::path::Path::new("/nonexistent/root");
        assert!(matches!(
            root_error(path, &std::io::Error::from_raw_os_error(libc::ENOENT)),
            ChanError::WorkspaceRootMissing(_)
        ));
        assert!(matches!(
            root_error(path, &std::io::Error::from_raw_os_error(libc::ENOTCONN)),
            ChanError::RootUnavailable { .. }
        ));
        // Anything unclassified keeps its previous generic mapping rather than
        // silently joining either terminal bucket.
        assert!(matches!(
            root_error(path, &std::io::Error::from_raw_os_error(libc::EACCES)),
            ChanError::Io(_)
        ));
    }

    #[test]
    fn try_exists_reports_absence_as_a_value() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("there.md"), "x").expect("seed");
        let fs = fs_at(dir.path());
        assert!(fs.try_exists("there.md").expect("present"));
        assert!(!fs.try_exists("gone.md").expect("absent is a value"));
    }

    /// A name under a parent that is a regular file cannot be looked at:
    /// the look fails with "not a directory", which is an error, not an
    /// absence.
    #[cfg(unix)]
    #[test]
    fn try_exists_answers_an_error_under_a_parent_that_is_not_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("sub"), "a file").expect("seed");
        let fs = fs_at(dir.path());

        let looked = fs.try_exists("sub/a.md");

        assert!(matches!(looked, Err(ChanError::Io(_))), "{looked:?}");
    }

    /// A name under a directory the process may not search cannot be looked
    /// at: the look fails with a permission error, which is an error, not
    /// an absence.
    #[cfg(unix)]
    #[test]
    fn try_exists_answers_an_error_under_a_parent_it_cannot_search() {
        use std::os::unix::fs::PermissionsExt as _;

        /// Gives the directory its permissions back, also when an assertion
        /// fails, so the temporary tree can be removed.
        struct Searchable(std::path::PathBuf);
        impl Drop for Searchable {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).expect("create sub");
        std::fs::write(sub.join("a.md"), "x").expect("seed");
        let fs = fs_at(dir.path());
        let _searchable = Searchable(sub.clone());
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000))
            .expect("take the directory's permissions");
        if std::fs::symlink_metadata(sub.join("a.md")).is_ok() {
            eprintln!("SKIPPED: this process looks through a 0o000 directory");
            return;
        }

        let looked = fs.try_exists("sub/a.md");

        assert!(matches!(looked, Err(ChanError::Io(_))), "{looked:?}");
    }

    /// The look answers `false` for a name that is not there and for one
    /// that is not a regular file, and `true` for a regular file.
    #[test]
    fn try_exists_answers_false_for_absence_and_for_what_is_not_a_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("file.md"), "x").expect("seed");
        std::fs::create_dir(dir.path().join("folder.md")).expect("folder");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("file.md", dir.path().join("link.md")).expect("link");
            std::os::unix::fs::symlink("nowhere.md", dir.path().join("dangling.md"))
                .expect("dangling link");
        }
        let fs = fs_at(dir.path());
        assert!(matches!(fs.try_exists("file.md"), Ok(true)));
        assert!(matches!(fs.try_exists("gone.md"), Ok(false)));
        assert!(matches!(fs.try_exists("folder.md"), Ok(false)));
        #[cfg(unix)]
        {
            assert!(matches!(fs.try_exists("link.md"), Ok(false)));
            assert!(matches!(fs.try_exists("dangling.md"), Ok(false)));
        }
    }

    #[test]
    fn revalidate_is_a_no_op_on_a_healthy_unchanged_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs = fs_at(dir.path());
        assert!(
            !fs.revalidate().expect("healthy root"),
            "nothing to refresh"
        );
        fs.ensure_root_available().expect("root is available");
    }

    #[cfg(unix)]
    #[test]
    fn a_recreated_root_stays_terminal_and_is_never_adopted() {
        // WL-13/WL-14: a root that was deleted and remade is a DIFFERENT
        // directory. The remount adoption path must not launder it back into a
        // healthy workspace, so the inode change keeps it terminal.
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = fs_at(&root);
        std::fs::remove_dir_all(&root).expect("remove root");
        std::fs::create_dir(&root).expect("recreate root");
        assert!(
            matches!(fs.revalidate(), Err(ChanError::WorkspaceRootMissing(_))),
            "a recreated root must not be adopted as a remount"
        );
        assert!(matches!(
            fs.ensure_root_available(),
            Err(ChanError::WorkspaceRootMissing(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_deleted_root_reports_missing_not_unreachable() {
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("ws");
        std::fs::create_dir(&root).expect("create root");
        let fs = fs_at(&root);
        std::fs::remove_dir_all(&root).expect("remove root");
        assert!(matches!(
            fs.ensure_root_available(),
            Err(ChanError::WorkspaceRootMissing(_))
        ));
    }

    /// A root path whose look fails for another reason than absence, here
    /// a parent the process may not search, is not known to name another
    /// directory or nothing: the opener's answer is the look's own failure,
    /// never a moved root.
    #[cfg(unix)]
    #[test]
    fn a_root_path_that_cannot_be_looked_at_is_not_answered_as_moved() {
        use std::os::unix::fs::PermissionsExt as _;

        /// Gives the parent its search permission back, also when an
        /// assertion fails, so the temporary tree can be removed.
        struct Searchable(std::path::PathBuf);
        impl Drop for Searchable {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let base = tempfile::tempdir().expect("tempdir");
        let parent = base.path().join("parent");
        let root = parent.join("root");
        std::fs::create_dir_all(&root).expect("create root");
        let held = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())
            .expect("open root");
        let _searchable = Searchable(parent.clone());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000))
            .expect("take the parent's permissions");
        let privileged = std::fs::symlink_metadata(&root).is_ok();

        let looked = RootedFs::ensure_path_names_root(&root, &held);

        if privileged {
            eprintln!("SKIPPED: this process looks through a 0o000 directory");
            return;
        }
        let error = looked.expect_err("a root path that cannot be looked at");
        assert!(!crate::no_replace::was_moved(&error), "{error}");
        assert_eq!(error.kind(), std::io::ErrorKind::Other, "{error}");
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;
    use std::fs;

    const WORKSPACE: ListPolicy = ListPolicy {
        hide_internal_top_level: true,
        skip_non_utf8: false,
    };
    const STANDALONE: ListPolicy = ListPolicy {
        hide_internal_top_level: false,
        skip_non_utf8: true,
    };

    fn names(rooted: &RootedFs, rel: &str, policy: ListPolicy) -> Vec<String> {
        let mut names: Vec<String> = rooted
            .list_with(rel, policy)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        names
    }

    /// A listing taken while a streamed write is still feeding its temporary
    /// (an upload in progress) shows the directory as it was, under both
    /// owners' policies, for a create and for a replace.
    #[test]
    fn a_listing_omits_an_in_flight_atomic_write_temporary() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        // Names beside the reserved prefix stay ordinary user content.
        fs::write(root.path().join("sub/.chan-note"), "user").unwrap();
        fs::write(root.path().join("sub/.chan-writer"), "user").unwrap();
        for (policy, before) in [
            (WORKSPACE, vec![".chan-note", ".chan-writer"]),
            (STANDALONE, vec![".chan-note", ".chan-writer", "upload.bin"]),
        ] {
            rooted
                .write_atomic_stream("sub/upload.bin", AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"partial")?;
                    let on_disk: Vec<String> = fs::read_dir(root.path().join("sub"))
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                        .collect();
                    assert!(
                        on_disk
                            .iter()
                            .any(|name| fs_ops::is_atomic_write_temp_name(name)),
                        "the write's temporary is on disk: {on_disk:?}"
                    );
                    assert_eq!(names(&rooted, "sub", policy), before);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            names(&rooted, "sub", WORKSPACE),
            [".chan-note", ".chan-writer", "upload.bin"]
        );
    }

    /// A folder with the trash's hidden name (a folder being moved to the
    /// trash) and a file with it are left out under both owners' policies;
    /// names beside the prefix stay listed.
    #[test]
    fn a_listing_omits_the_trash_hidden_name() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).unwrap();
        fs::create_dir_all(root.path().join("sub/.chan-trash-del-1")).unwrap();
        fs::write(root.path().join("sub/.chan-trash-del-1/inner.md"), "user").unwrap();
        fs::write(root.path().join("sub/.chan-trash-del-2"), "user").unwrap();
        fs::write(root.path().join("sub/.chan-trash-delx"), "user").unwrap();
        fs::write(root.path().join("sub/chan-trash-del-1"), "user").unwrap();
        for policy in [WORKSPACE, STANDALONE] {
            assert_eq!(
                names(&rooted, "sub", policy),
                [".chan-trash-delx", "chan-trash-del-1"]
            );
        }
    }
}

/// Creates that must not take a name another writer holds, and replaces
/// that must not land on any file but the one they judged. Each race is
/// staged at the publish point through `judged_publish_hooks`.
#[cfg(test)]
mod create_and_judged_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, RootedFs) {
        let root = tempfile::tempdir().expect("tempdir");
        let rooted = RootedFs::open(root.path().to_path_buf(), 1 << 20).expect("open rooted fs");
        (root, rooted)
    }

    /// Names in `dir` from the namespace writes keep their temporaries in.
    fn temporaries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| fs_ops::is_atomic_write_temp_name(name))
            .collect()
    }

    /// Set `hook` at the publish point of the next write of `rel` under
    /// `rooted`, and answer the guard and a flag the hook raises as it runs.
    fn at_publish(
        rooted: &RootedFs,
        rel: &str,
        hook: impl FnOnce() + Send + 'static,
    ) -> (judged_publish_hooks::HookGuard, Arc<AtomicBool>) {
        let fired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&fired);
        let guard = judged_publish_hooks::set(&rooted.root().join(rel), move || {
            flag.store(true, Ordering::SeqCst);
            hook();
        });
        (guard, fired)
    }

    fn fired(flag: &AtomicBool) -> bool {
        flag.load(Ordering::SeqCst)
    }

    fn assert_taken<T: std::fmt::Debug>(result: &Result<T>, rel: &str) {
        assert!(
            matches!(result, Err(ChanError::PathAlreadyExists(path)) if path == rel),
            "{rel}: {result:?}"
        );
    }

    fn write_chunk(text: &'static str) -> impl FnOnce(&mut dyn AtomicWriteSink) -> Result<()> {
        move |sink| sink.write_chunk(text.as_bytes())
    }

    /// An entry another writer puts at a name a create wants.
    #[derive(Clone, Copy, Debug)]
    enum Entry {
        Directory,
        #[cfg(unix)]
        Symlink,
        #[cfg(unix)]
        Fifo,
        #[cfg(unix)]
        ReadOnlyFile,
    }

    impl Entry {
        fn all() -> Vec<Self> {
            #[allow(unused_mut)]
            let mut all = vec![Self::Directory];
            #[cfg(unix)]
            all.extend([Self::Symlink, Self::Fifo, Self::ReadOnlyFile]);
            all
        }

        fn make(self, path: &Path) {
            match self {
                Self::Directory => std::fs::create_dir(path).expect("make directory"),
                #[cfg(unix)]
                Self::Symlink => std::os::unix::fs::symlink("elsewhere", path).expect("symlink"),
                #[cfg(unix)]
                Self::Fifo => {
                    let status = std::process::Command::new("mkfifo")
                        .arg(path)
                        .status()
                        .expect("mkfifo");
                    assert!(status.success(), "mkfifo: {status}");
                }
                #[cfg(unix)]
                Self::ReadOnlyFile => {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::write(path, "theirs").expect("write theirs");
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))
                        .expect("chmod");
                }
            }
        }

        fn assert_kept(self, path: &Path) {
            let meta = std::fs::symlink_metadata(path).expect("the entry is still there");
            match self {
                Self::Directory => assert!(meta.is_dir(), "{self:?}"),
                #[cfg(unix)]
                Self::Symlink => assert_eq!(
                    std::fs::read_link(path).expect("read link"),
                    Path::new("elsewhere")
                ),
                #[cfg(unix)]
                Self::Fifo => {
                    use std::os::unix::fs::FileTypeExt as _;
                    assert!(meta.file_type().is_fifo(), "{self:?}");
                }
                #[cfg(unix)]
                Self::ReadOnlyFile => {
                    use std::os::unix::fs::PermissionsExt as _;
                    assert_eq!(std::fs::read_to_string(path).expect("read"), "theirs");
                    assert_eq!(meta.permissions().mode() & 0o777, 0o444);
                }
            }
        }
    }

    #[test]
    fn a_create_with_content_keeps_a_file_put_at_the_name_before_it_publishes() {
        let (root, rooted) = fixture();
        let target = root.path().join("new.md");
        let (_guard, hook) = at_publish(&rooted, "new.md", {
            let target = target.clone();
            move || std::fs::write(target, "theirs").expect("write theirs")
        });

        let result = rooted.create_text_new("new.md", "mine");

        assert!(fired(&hook));
        assert_taken(&result, "new.md");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    #[test]
    fn a_create_with_content_lands_whole_and_an_empty_create_lands_empty() {
        let (root, rooted) = fixture();
        rooted.create_text_new("sub/new.md", "hello").unwrap();
        rooted.create_text_new("sub/empty.md", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("sub/new.md")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::metadata(root.path().join("sub/empty.md"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(temporaries(&root.path().join("sub")), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_create_onto_a_name_taken_at_its_claim_keeps_that_file() {
        use std::cell::Cell;
        use std::rc::Rc;

        let (root, rooted) = fixture();
        let target = root.path().join("empty.md");
        let claimed = Rc::new(Cell::new(false));
        create_claim::set({
            let claimed = Rc::clone(&claimed);
            let target = target.clone();
            move || {
                claimed.set(true);
                std::fs::write(target, "theirs").expect("write theirs");
            }
        });

        let result = rooted.create_text_new("empty.md", "");

        assert!(claimed.get());
        assert_taken(&result, "empty.md");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
    }

    #[cfg(unix)]
    #[test]
    fn a_create_with_content_never_claims_the_name() {
        use std::cell::Cell;
        use std::rc::Rc;

        let (root, rooted) = fixture();
        let claimed = Rc::new(Cell::new(false));
        create_claim::set({
            let claimed = Rc::clone(&claimed);
            move || claimed.set(true)
        });
        let (_guard, hook) = at_publish(&rooted, "new.md", || {});

        rooted.create_text_new("new.md", "content").unwrap();

        assert!(!claimed.get(), "content is published, never claimed first");
        assert!(fired(&hook));
        assert_eq!(
            std::fs::read_to_string(root.path().join("new.md")).unwrap(),
            "content"
        );
    }

    #[test]
    fn create_bytes_lands_and_keeps_a_file_put_at_the_name_before_it_publishes() {
        let (root, rooted) = fixture();
        rooted.create_bytes("img/a.png", b"first").unwrap();
        assert_eq!(
            std::fs::read(root.path().join("img/a.png")).unwrap(),
            b"first"
        );
        let target = root.path().join("img/b.png");
        let (_guard, hook) = at_publish(&rooted, "img/b.png", {
            let target = target.clone();
            move || std::fs::write(target, "theirs").expect("write theirs")
        });

        let result = rooted.create_bytes("img/b.png", b"mine");

        assert!(fired(&hook));
        assert_taken(&result, "img/b.png");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        assert_eq!(temporaries(&root.path().join("img")), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn create_bytes_lands_without_the_native_rename_or_hard_links() {
        use crate::no_replace::hooks::{self, Arm};

        let _forced = hooks::force(Arm::Copy);
        let (root, rooted) = fixture();
        rooted.create_bytes("a.png", b"bytes").unwrap();
        assert_eq!(std::fs::read(root.path().join("a.png")).unwrap(), b"bytes");
        assert_taken(&rooted.create_bytes("a.png", b"again"), "a.png");
        let target = root.path().join("b.png");
        let (_guard, hook) = at_publish(&rooted, "b.png", {
            let target = target.clone();
            move || std::fs::write(target, "theirs").expect("write theirs")
        });

        let result = rooted.create_bytes("b.png", b"mine");

        assert!(fired(&hook));
        assert_taken(&result, "b.png");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        assert_eq!(std::fs::read(root.path().join("a.png")).unwrap(), b"bytes");
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    #[test]
    fn a_name_taken_before_a_create_refuses_it_whatever_holds_it() {
        for entry in Entry::all() {
            let (root, rooted) = fixture();
            let target = root.path().join("taken");
            entry.make(&target);

            let staged =
                rooted.stage_create_stream("taken", AtomicWriteKind::Bytes, write_chunk("mine"));
            let streamed =
                rooted.create_atomic_stream("taken", AtomicWriteKind::Bytes, write_chunk("mine"));

            assert_taken(&staged, "taken");
            assert_taken(&streamed, "taken");
            entry.assert_kept(&target);
            assert_eq!(temporaries(root.path()), Vec::<String>::new(), "{entry:?}");
        }
    }

    #[test]
    fn a_name_taken_after_a_create_was_staged_keeps_its_entry() {
        for entry in Entry::all() {
            let (root, rooted) = fixture();
            let target = root.path().join("late");
            let staged = rooted
                .stage_create_stream("late", AtomicWriteKind::Bytes, write_chunk("mine"))
                .unwrap();
            let (_guard, hook) = at_publish(&rooted, "late", {
                let target = target.clone();
                move || entry.make(&target)
            });

            let result = rooted.commit_staged(staged, fs_ops::Publication::CreateNew);

            assert!(fired(&hook), "{entry:?}");
            assert_taken(&result, "late");
            entry.assert_kept(&target);
            assert_eq!(temporaries(root.path()), Vec::<String>::new(), "{entry:?}");
        }
    }

    #[test]
    fn a_name_taken_while_a_create_streamed_keeps_its_entry() {
        for entry in Entry::all() {
            let (root, rooted) = fixture();
            let target = root.path().join("late");
            let (_guard, hook) = at_publish(&rooted, "late", {
                let target = target.clone();
                move || entry.make(&target)
            });

            let result =
                rooted.create_atomic_stream("late", AtomicWriteKind::Bytes, write_chunk("mine"));

            assert!(fired(&hook), "{entry:?}");
            assert_taken(&result, "late");
            entry.assert_kept(&target);
            assert_eq!(temporaries(root.path()), Vec::<String>::new(), "{entry:?}");
        }
    }

    #[test]
    fn a_staged_create_and_a_streamed_create_land() {
        let (root, rooted) = fixture();
        let staged = rooted
            .stage_create_stream(
                "dir/staged.md",
                AtomicWriteKind::Text,
                write_chunk("staged"),
            )
            .unwrap();
        let stat = rooted
            .commit_staged(staged, fs_ops::Publication::CreateNew)
            .unwrap();
        assert_eq!(stat.size, 6);
        rooted
            .create_atomic_stream(
                "dir/streamed.md",
                AtomicWriteKind::Text,
                write_chunk("streamed"),
            )
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("dir/staged.md")).unwrap(),
            "staged"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("dir/streamed.md")).unwrap(),
            "streamed"
        );
        assert_eq!(temporaries(&root.path().join("dir")), Vec::<String>::new());
    }

    /// A text create finds the entry that has its name before it asks the
    /// editable-text gate: a directory `images` or a binary file `late.png`
    /// there is the taken name, never "not editable text", through every
    /// create entry point of either facade. A free name that is not text by
    /// its name is still not editable text, and nothing is made for it, not
    /// even its folder.
    #[test]
    fn a_text_create_finds_a_taken_name_before_the_text_gate() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("images")).unwrap();
        std::fs::write(root.path().join("late.png"), b"\x00\x00").unwrap();
        let mini = crate::MiniWorkspace::open(root.path(), root.path(), 1 << 20)
            .expect("open mini workspace");
        let text = AtomicWriteKind::Text;
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (rel, answer) in [
            ("images", "Err(PathAlreadyExists(\"images\"))"),
            ("late.png", "Err(PathAlreadyExists(\"late.png\"))"),
            ("free.png", "Err(NotEditableText(\"free.png\"))"),
            ("sub/free.png", "Err(NotEditableText(\"sub/free.png\"))"),
        ] {
            for (entry, result) in [
                ("create_text_new", rooted.create_text_new(rel, "")),
                (
                    "create_text_new, content",
                    rooted.create_text_new(rel, "text"),
                ),
                (
                    "create_atomic_stream",
                    rooted
                        .create_atomic_stream(rel, text, write_chunk("text"))
                        .map(drop),
                ),
                (
                    "stage_create_stream",
                    rooted
                        .stage_create_stream(rel, text, write_chunk("text"))
                        .map(drop),
                ),
                ("mini create_file", mini.create_file(rel, "text")),
                (
                    "mini create_atomic_stream",
                    mini.create_atomic_stream(rel, text, write_chunk("text"))
                        .map(drop),
                ),
            ] {
                answers.push((rel, entry, format!("{result:?}")));
                expected.push((rel, entry, answer.to_string()));
            }
        }
        assert_eq!(answers, expected);
        assert!(root.path().join("images").is_dir());
        assert_eq!(
            std::fs::read(root.path().join("late.png")).unwrap(),
            b"\x00\x00"
        );
        assert!(std::fs::symlink_metadata(root.path().join("free.png")).is_err());
        assert!(
            std::fs::symlink_metadata(root.path().join("sub")).is_err(),
            "a refused create makes no folder"
        );
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    /// A folder with open handles inside cannot be renamed on Windows.
    #[cfg(unix)]
    #[test]
    fn a_staged_create_whose_folder_moved_away_is_a_write_conflict() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        let staged = rooted
            .stage_create_stream("dir/new.bin", AtomicWriteKind::Bytes, write_chunk("mine"))
            .unwrap();
        std::fs::rename(root.path().join("dir"), root.path().join("moved")).unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();

        let result = rooted.commit_staged(staged, fs_ops::Publication::CreateNew);

        assert!(
            matches!(
                result,
                Err(ChanError::WriteConflict {
                    current_mtime_ns: None
                })
            ),
            "{result:?}"
        );
        assert!(std::fs::symlink_metadata(root.path().join("dir/new.bin")).is_err());
        assert!(std::fs::symlink_metadata(root.path().join("moved/new.bin")).is_err());
        assert_eq!(temporaries(&root.path().join("dir")), Vec::<String>::new());
        assert_eq!(
            temporaries(&root.path().join("moved")),
            Vec::<String>::new()
        );
    }

    /// The path every write whose folder is swapped writes.
    #[cfg(unix)]
    const SWAPPED: &str = "notes/a.md";

    /// A write of [`SWAPPED`] holding "mine", through one facade in one
    /// form.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Form {
        WorkspaceStagedCreate,
        WorkspaceStagedCreateOnly,
        WorkspaceStagedReplace,
        WorkspaceStagedJudged,
        WorkspaceStreamedCreate,
        WorkspaceTextCreate,
        WorkspaceJudged,
        WorkspaceReplace,
        MiniStreamedCreate,
        MiniTextCreate,
        MiniJudged,
        MiniReplace,
    }

    /// A reported staged commit's answer as the other forms answer: a
    /// failure, and a publication whose look after it failed, are the
    /// error.
    #[cfg(unix)]
    fn reported(
        committed: std::result::Result<fs_ops::Committed, fs_ops::WriteFailure>,
    ) -> Result<()> {
        match committed {
            Ok(fs_ops::Committed::Written { .. }) => Ok(()),
            Ok(fs_ops::Committed::Unconfirmed { error })
            | Err(fs_ops::WriteFailure { error, .. }) => Err(error),
        }
    }

    /// The facade a [`Form`] writes through.
    #[cfg(unix)]
    enum Facade {
        Workspace {
            _cfg: tempfile::TempDir,
            workspace: Arc<crate::Workspace>,
        },
        Mini(crate::MiniWorkspace),
    }

    #[cfg(unix)]
    impl Facade {
        fn root(&self) -> &Path {
            match self {
                Self::Workspace { workspace, .. } => workspace.root(),
                Self::Mini(mini) => mini.root(),
            }
        }
    }

    #[cfg(unix)]
    impl Form {
        /// Every form whose publish point runs the path's hook.
        const AT_PUBLISH: [Self; 10] = [
            Self::WorkspaceStagedCreate,
            Self::WorkspaceStagedCreateOnly,
            Self::WorkspaceStagedReplace,
            Self::WorkspaceStagedJudged,
            Self::WorkspaceStreamedCreate,
            Self::WorkspaceTextCreate,
            Self::WorkspaceJudged,
            Self::MiniStreamedCreate,
            Self::MiniTextCreate,
            Self::MiniJudged,
        ];

        /// Every form that streams its body and publishes in one call.
        const ONE_PHASE: [Self; 4] = [
            Self::WorkspaceStreamedCreate,
            Self::WorkspaceReplace,
            Self::MiniStreamedCreate,
            Self::MiniReplace,
        ];

        /// Whether the form replaces a file already at the path.
        fn replaces(self) -> bool {
            matches!(
                self,
                Self::WorkspaceStagedReplace
                    | Self::WorkspaceStagedJudged
                    | Self::WorkspaceJudged
                    | Self::WorkspaceReplace
                    | Self::MiniJudged
                    | Self::MiniReplace
            )
        }

        fn facade(self, root: &Path) -> Facade {
            if matches!(
                self,
                Self::MiniStreamedCreate
                    | Self::MiniTextCreate
                    | Self::MiniJudged
                    | Self::MiniReplace
            ) {
                return Facade::Mini(
                    crate::MiniWorkspace::open(root, root, 1 << 20).expect("open mini workspace"),
                );
            }
            let cfg = tempfile::tempdir().expect("config dir");
            let library =
                crate::Library::open_at(cfg.path().join("config.toml")).expect("open library");
            library
                .register_workspace(root)
                .expect("register workspace");
            let workspace = library.open_workspace(root).expect("open workspace");
            Facade::Workspace {
                _cfg: cfg,
                workspace,
            }
        }

        fn write<F>(self, facade: &Facade, feed: F) -> Result<()>
        where
            F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
        {
            const BYTES: AtomicWriteKind = AtomicWriteKind::Bytes;
            match (self, facade) {
                (Self::WorkspaceStagedCreate, Facade::Workspace { workspace, .. }) => {
                    let staged = workspace.stage_create_stream(SWAPPED, BYTES, feed)?;
                    workspace.commit_staged_create_new(staged).map(drop)
                }
                (Self::WorkspaceStagedCreateOnly, Facade::Workspace { workspace, .. }) => {
                    let staged = workspace.stage_atomic_stream(SWAPPED, BYTES, feed)?;
                    reported(workspace.commit_staged_create_only(staged))
                }
                (Self::WorkspaceStagedReplace, Facade::Workspace { workspace, .. }) => {
                    let staged = workspace.stage_atomic_stream(SWAPPED, BYTES, feed)?;
                    reported(workspace.commit_staged(staged))
                }
                (Self::WorkspaceStagedJudged, Facade::Workspace { workspace, .. }) => {
                    let judgment = workspace.judge_file(SWAPPED)?;
                    let staged = workspace.stage_atomic_stream(SWAPPED, BYTES, feed)?;
                    workspace.commit_staged_judged(staged, judgment).map(drop)
                }
                (Self::WorkspaceStreamedCreate, Facade::Workspace { workspace, .. }) => workspace
                    .create_atomic_stream(SWAPPED, BYTES, feed)
                    .map(drop),
                (Self::WorkspaceTextCreate, Facade::Workspace { workspace, .. }) => {
                    workspace.create_file(SWAPPED, "mine")
                }
                (Self::WorkspaceJudged, Facade::Workspace { workspace, .. }) => workspace
                    .write_atomic_stream_judged(SWAPPED, BYTES, feed)
                    .map(drop),
                (Self::WorkspaceReplace, Facade::Workspace { workspace, .. }) => workspace
                    .write_atomic_stream(SWAPPED, BYTES, feed)
                    .map(drop),
                (Self::MiniStreamedCreate, Facade::Mini(mini)) => {
                    mini.create_atomic_stream(SWAPPED, BYTES, feed).map(drop)
                }
                (Self::MiniTextCreate, Facade::Mini(mini)) => mini.create_file(SWAPPED, "mine"),
                (Self::MiniJudged, Facade::Mini(mini)) => mini
                    .write_atomic_stream_judged(SWAPPED, BYTES, feed)
                    .map(drop),
                (Self::MiniReplace, Facade::Mini(mini)) => {
                    mini.write_atomic_stream(SWAPPED, BYTES, feed).map(drop)
                }
                (form, _) => panic!("{form:?} goes through the other facade"),
            }
        }
    }

    /// A root holding `notes`, with "old" at [`SWAPPED`] for a form that
    /// replaces it.
    #[cfg(unix)]
    fn swap_fixture(form: Form) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(root.path().join("notes")).expect("make notes");
        if form.replaces() {
            std::fs::write(root.path().join(SWAPPED), "old").expect("write old");
        }
        root
    }

    /// Another writer renames `notes` to `saved`, makes a new `notes` and
    /// puts a file of its own at [`SWAPPED`].
    #[cfg(unix)]
    fn swap_folder(root: &Path) {
        std::fs::rename(root.join("notes"), root.join("saved")).expect("move notes aside");
        std::fs::create_dir(root.join("notes")).expect("make a new notes");
        std::fs::write(root.join(SWAPPED), "new occupant").expect("write theirs");
    }

    /// What a write whose folder was swapped left: `(the form, the swap
    /// ran, the answer, the file at the path, the names in the moved
    /// folder, the bytes of the file moved with it, the temporaries in the
    /// path's folder)`.
    #[cfg(unix)]
    type SwapOutcome = (
        Form,
        bool,
        String,
        String,
        Vec<String>,
        Option<String>,
        Vec<String>,
    );

    #[cfg(unix)]
    fn swap_outcome(form: Form, swapped: bool, root: &Path, result: Result<()>) -> SwapOutcome {
        let mut moved: Vec<String> = std::fs::read_dir(root.join("saved"))
            .map(|entries| {
                entries
                    .map(|entry| {
                        entry
                            .expect("entry")
                            .file_name()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        moved.sort();
        (
            form,
            swapped,
            match result {
                Err(ChanError::WriteConflict { .. }) => "write conflict".to_string(),
                other => format!("{other:?}"),
            },
            std::fs::read_to_string(root.join(SWAPPED)).expect("read the path"),
            moved,
            std::fs::read_to_string(root.join("saved/a.md")).ok(),
            temporaries(&root.join("notes")),
        )
    }

    /// What every write whose folder was swapped must leave: the write
    /// conflict, the other writer's file at the path, nothing gained by
    /// the moved folder, and no temporary at the path.
    #[cfg(unix)]
    fn swap_kept(form: Form) -> SwapOutcome {
        (
            form,
            true,
            "write conflict".to_string(),
            "new occupant".to_string(),
            if form.replaces() {
                vec!["a.md".to_string()]
            } else {
                Vec::new()
            },
            form.replaces().then(|| "old".to_string()),
            Vec::new(),
        )
    }

    /// A write publishes only into the folder its path names once the
    /// body is synced and the publish point has run: a folder renamed
    /// aside there, with a new folder and another writer's file put at the
    /// path, publishes nothing, staged or in one call, created, replaced or
    /// judged, through either facade.
    /// A folder with open handles inside cannot be renamed on Windows.
    #[cfg(unix)]
    #[test]
    fn a_write_whose_folder_is_swapped_at_its_publish_point_publishes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for form in Form::AT_PUBLISH {
            let root = swap_fixture(form);
            let facade = form.facade(root.path());
            let swapped = Arc::new(AtomicBool::new(false));
            let _guard = judged_publish_hooks::set(&facade.root().join(SWAPPED), {
                let (swapped, root) = (Arc::clone(&swapped), root.path().to_path_buf());
                move || {
                    swapped.store(true, Ordering::SeqCst);
                    swap_folder(&root);
                }
            });

            let result = form.write(&facade, write_chunk("mine"));

            answers.push(swap_outcome(form, fired(&swapped), root.path(), result));
            expected.push(swap_kept(form));
        }
        assert_eq!(answers, expected);
    }

    /// A write that streams and publishes in one call publishes only into
    /// the folder its path names once its body is in: a folder swapped
    /// while the body streams publishes nothing.
    #[cfg(unix)]
    #[test]
    fn a_one_phase_write_whose_folder_is_swapped_while_its_body_streams_publishes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for form in Form::ONE_PHASE {
            let root = swap_fixture(form);
            let facade = form.facade(root.path());
            let swapped = Arc::new(AtomicBool::new(false));

            let result = form.write(&facade, {
                let (swapped, root) = (Arc::clone(&swapped), root.path().to_path_buf());
                move |sink: &mut dyn AtomicWriteSink| {
                    sink.write_chunk(b"mine")?;
                    swap_folder(&root);
                    swapped.store(true, Ordering::SeqCst);
                    Ok(())
                }
            });

            answers.push(swap_outcome(form, fired(&swapped), root.path(), result));
            expected.push(swap_kept(form));
        }
        assert_eq!(answers, expected);
    }

    /// How a write whose workspace root is replaced under it writes: "mine"
    /// into a file, an empty file for an empty text create, or, for a
    /// directory create, a new directory.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum RootedWrite {
        StagedCreate,
        StagedReplace,
        StagedJudged,
        StreamedCreate,
        TextCreate,
        EmptyTextCreate,
        StreamedReplace,
        DirectoryCreate,
    }

    #[cfg(unix)]
    impl RootedWrite {
        const ALL: [Self; 8] = [
            Self::StagedCreate,
            Self::StagedReplace,
            Self::StagedJudged,
            Self::StreamedCreate,
            Self::TextCreate,
            Self::EmptyTextCreate,
            Self::StreamedReplace,
            Self::DirectoryCreate,
        ];

        /// Whether the write replaces a file already at its path.
        fn replaces(self) -> bool {
            matches!(
                self,
                Self::StagedReplace | Self::StagedJudged | Self::StreamedReplace
            )
        }

        /// Write at `rel` through `rooted`, `feed` streaming the body; a
        /// text create has no body to stream and writes "mine", an empty
        /// text create writes nothing, and a directory create makes a
        /// directory.
        fn write<F>(self, rooted: &RootedFs, rel: &str, feed: F) -> Result<()>
        where
            F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
        {
            const BYTES: AtomicWriteKind = AtomicWriteKind::Bytes;
            match self {
                Self::StagedCreate => {
                    let staged = rooted.stage_create_stream(rel, BYTES, feed)?;
                    rooted
                        .commit_staged(staged, fs_ops::Publication::CreateNew)
                        .map(drop)
                }
                Self::StagedReplace => {
                    let staged = rooted.stage_atomic_stream(rel, BYTES, feed)?;
                    rooted
                        .commit_staged(staged, fs_ops::Publication::Replace)
                        .map(drop)
                }
                Self::StagedJudged => {
                    let judgment = rooted.judge_file(rel)?;
                    let staged = rooted.stage_atomic_stream(rel, BYTES, feed)?;
                    rooted.commit_staged_judged(staged, judgment).map(drop)
                }
                Self::StreamedCreate => rooted.create_atomic_stream(rel, BYTES, feed).map(drop),
                Self::TextCreate => rooted.create_text_new(rel, "mine"),
                Self::EmptyTextCreate => rooted.create_text_new(rel, ""),
                Self::StreamedReplace => rooted.write_atomic_stream(rel, BYTES, feed).map(drop),
                Self::DirectoryCreate => rooted.create_dir_new(rel),
            }
        }
    }

    /// Every entry under `dir` by its path there, with the bytes of each
    /// file as text; nothing for a `dir` that is not there.
    #[cfg(unix)]
    fn tree(dir: &Path) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&next) else {
                continue;
            };
            for entry in entries {
                let path = entry.expect("entry").path();
                let rel = path
                    .strip_prefix(dir)
                    .expect("under the dir")
                    .to_string_lossy()
                    .into_owned();
                if path.is_dir() {
                    out.push((rel, None));
                    pending.push(path);
                } else {
                    let bytes = std::fs::read(&path).expect("read a file");
                    out.push((rel, Some(String::from_utf8_lossy(&bytes).into_owned())));
                }
            }
        }
        out.sort();
        out
    }

    /// Another program renames the root of `rooted` to `moved` and makes a
    /// new directory at the root's path. With `adopt`, `rooted` then holds
    /// the new directory's handle as [`RootedFs::revalidate`] holds the
    /// handle of a root remounted at its path, put in place as `revalidate`
    /// puts it: a rename cannot give the new directory the old one's inode,
    /// which is what lets `revalidate` adopt it.
    #[cfg(unix)]
    fn replace_root(rooted: &RootedFs, moved: &Path, adopt: bool) {
        std::fs::rename(rooted.root(), moved).expect("move the root aside");
        std::fs::create_dir(rooted.root()).expect("make a new root");
        if adopt {
            let handle = RootedFs::open_root_handle(rooted.root()).expect("open the new root");
            *rooted.root.write().unwrap_or_else(|e| e.into_inner()) = handle;
        }
    }

    /// A write publishes only while the configured root path still names
    /// the root handle the write resolved at its start: a root renamed aside
    /// once the body is in, with a new directory made at its path, gains
    /// nothing and loses nothing, staged or in one call, created, replaced
    /// or judged, a file or a directory, at the root's top or in a folder,
    /// and the new directory stays empty. The swap is made at the publish
    /// point (for a directory create, just before its `mkdir`), or, for the
    /// one-phase replace, which has none, as its body streams. The write
    /// answers what the root check says of the root, missing; where the
    /// root has taken up the new directory's handle, as for a remount, the
    /// root check passes and the write is the write conflict.
    #[cfg(unix)]
    #[test]
    fn a_write_whose_root_is_replaced_before_it_publishes_publishes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for write in RootedWrite::ALL {
            for rel in ["a.md", "notes/a.md"] {
                for adopt in [false, true] {
                    let parent = tempfile::tempdir().expect("tempdir");
                    let root = parent.path().join("ws");
                    std::fs::create_dir_all(root.join("notes")).expect("make the root");
                    if write.replaces() {
                        std::fs::write(root.join(rel), "old").expect("write old");
                    }
                    let before = tree(&root);
                    let rooted =
                        Arc::new(RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs"));
                    let moved = parent.path().join("moved");
                    let swapped = Arc::new(AtomicBool::new(false));
                    let swap = {
                        let (rooted, moved) = (Arc::clone(&rooted), moved.clone());
                        let swapped = Arc::clone(&swapped);
                        move || {
                            replace_root(&rooted, &moved, adopt);
                            swapped.store(true, Ordering::SeqCst);
                        }
                    };

                    let result = if write == RootedWrite::StreamedReplace {
                        write.write(&rooted, rel, move |sink: &mut dyn AtomicWriteSink| {
                            sink.write_chunk(b"mine")?;
                            swap();
                            Ok(())
                        })
                    } else {
                        let _guard = judged_publish_hooks::set(&root.join(rel), swap);
                        write.write(&rooted, rel, write_chunk("mine"))
                    };

                    let answer = match &result {
                        Err(ChanError::WorkspaceRootMissing(path)) if *path == root => {
                            "root missing".to_string()
                        }
                        Err(ChanError::WriteConflict { .. }) => "write conflict".to_string(),
                        other => format!("{other:?}"),
                    };
                    answers.push((
                        write,
                        rel,
                        adopt,
                        fired(&swapped),
                        answer,
                        tree(&moved),
                        tree(&root),
                    ));
                    expected.push((
                        write,
                        rel,
                        adopt,
                        true,
                        if adopt {
                            "write conflict"
                        } else {
                            "root missing"
                        }
                        .to_string(),
                        before,
                        Vec::new(),
                    ));
                }
            }
        }
        assert_eq!(
            answers, expected,
            "(the write, its path, the new root adopted, the swap ran, the answer, the moved \
             tree, the tree at the root path)"
        );
    }

    /// A create reads no mode from what has its name: an entry there when
    /// the commit begins and gone by its rename leaves the new file with
    /// the mode a create gives, not the entry's.
    #[cfg(unix)]
    #[test]
    fn a_create_takes_no_mode_from_an_entry_that_left_the_name_before_it_published() {
        use std::os::unix::fs::PermissionsExt as _;

        let (root, rooted) = fixture();
        rooted
            .create_atomic_stream("control.bin", AtomicWriteKind::Bytes, write_chunk("x"))
            .unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let created = mode(&root.path().join("control.bin"));
        let foreign = 0o604;
        assert_ne!(created, foreign);
        let target = root.path().join("new.bin");
        let staged = rooted
            .stage_create_stream("new.bin", AtomicWriteKind::Bytes, write_chunk("mine"))
            .unwrap();
        std::fs::write(&target, "theirs").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(foreign)).unwrap();
        let (_guard, hook) = at_publish(&rooted, "new.bin", {
            let target = target.clone();
            move || std::fs::remove_file(target).expect("remove theirs")
        });

        rooted
            .commit_staged(staged, fs_ops::Publication::CreateNew)
            .unwrap();

        assert!(fired(&hook));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
        assert_eq!(format!("{:o}", mode(&target)), format!("{created:o}"));
    }

    #[test]
    fn create_dir_new_refuses_a_taken_leaf_and_reports_a_file_on_the_way_as_itself() {
        let (root, rooted) = fixture();
        std::fs::write(root.path().join("file"), "theirs").unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();

        assert_taken(&rooted.create_dir_new("file"), "file");
        assert_taken(&rooted.create_dir_new("dir"), "dir");
        for rel in ["file/sub", "file/sub/leaf"] {
            let result = rooted.create_dir_new(rel);
            assert!(
                result.is_err() && !matches!(result, Err(ChanError::PathAlreadyExists(_))),
                "{rel}: {result:?}"
            );
        }
        rooted.create_dir_new("a/b/c").unwrap();

        assert!(root.path().join("a/b/c").is_dir());
        assert_eq!(
            std::fs::read_to_string(root.path().join("file")).unwrap(),
            "theirs"
        );
    }

    #[test]
    fn create_dir_new_keeps_a_file_or_a_directory_made_at_the_leaf_meanwhile() {
        for late_directory in [false, true] {
            let (root, rooted) = fixture();
            let target = root.path().join("parent/leaf");
            let (_guard, hook) = at_publish(&rooted, "parent/leaf", {
                let target = target.clone();
                move || {
                    if late_directory {
                        std::fs::create_dir(&target).expect("make directory");
                        std::fs::write(target.join("inner"), "theirs").expect("write inner");
                    } else {
                        std::fs::write(&target, "theirs").expect("write theirs");
                    }
                }
            });

            let result = rooted.create_dir_new("parent/leaf");

            assert!(fired(&hook), "late directory: {late_directory}");
            assert_taken(&result, "parent/leaf");
            let kept = if late_directory {
                target.join("inner")
            } else {
                target.clone()
            };
            assert_eq!(std::fs::read_to_string(kept).unwrap(), "theirs");
        }
    }

    /// A file put where a folder above a new directory should be, after the
    /// directory create found its leaf free and before it makes the folders,
    /// is reported as the error that folder meets, never as a taken leaf.
    #[test]
    fn create_dir_new_reports_a_file_put_on_the_way_after_its_look_as_the_folders_error() {
        let (root, rooted) = fixture();
        let placed = Arc::new(AtomicBool::new(false));
        parents_window::set({
            let (placed, file) = (Arc::clone(&placed), root.path().join("a"));
            move || {
                std::fs::write(file, "theirs").expect("write theirs");
                placed.store(true, Ordering::SeqCst);
            }
        });

        let result = rooted.create_dir_new("a/b/leaf");

        assert!(fired(&placed), "the step ran");
        assert!(
            matches!(&result, Err(error) if !matches!(error, ChanError::PathAlreadyExists(_))),
            "{result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("a")).unwrap(),
            "theirs"
        );
    }

    /// The descriptors this process has open on the file whose device and
    /// inode are `node`, by every entry of `/proc/self/fd`.
    #[cfg(target_os = "linux")]
    fn descriptors_on(node: (u64, u64)) -> Vec<String> {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::read_dir("/proc/self/fd")
            .expect("read /proc/self/fd")
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                std::fs::metadata(entry.path()).is_ok_and(|meta| (meta.dev(), meta.ino()) == node)
            })
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// A judged replace has closed the handle that pins the judged file
    /// once it reaches its rename, so the rename never meets an open handle
    /// of the file it replaces. Every descriptor of the process is looked at
    /// there for one open on the judged file's inode. Nothing in the test
    /// opens that file, and its folder is this test's alone, so the
    /// judgment's handle is the only one that can be found: the look finds
    /// exactly that one right after the judgment, and none at the rename.
    /// A descriptor number reused by another file meanwhile is not on that
    /// inode and is not counted.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_judged_replace_has_closed_the_judgments_handle_when_it_renames() {
        use std::os::unix::fs::MetadataExt as _;

        let (root, rooted, target) = judged_fixture();
        let meta = std::fs::metadata(&target).unwrap();
        let judged = (meta.dev(), meta.ino());
        let judgment = rooted.judge_file("j.txt").unwrap();
        let while_held = descriptors_on(judged);
        let staged = rooted
            .stage_atomic_stream("j.txt", AtomicWriteKind::Bytes, write_chunk("after!!"))
            .unwrap();
        let at_rename = std::rc::Rc::new(std::cell::RefCell::new(None));
        fs_ops::judged_rename_window::set({
            let at_rename = std::rc::Rc::clone(&at_rename);
            move || *at_rename.borrow_mut() = Some(descriptors_on(judged))
        });

        rooted.commit_staged_judged(staged, judgment).unwrap();

        assert_eq!(
            (
                while_held.len(),
                at_rename.borrow().clone(),
                std::fs::read_to_string(&target).unwrap()
            ),
            (1, Some(Vec::new()), "after!!".to_string()),
            "(the judged file's descriptors while the judgment is held, at the rename, the file)"
        );
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    /// The file every judged replace below targets: seven bytes, so each
    /// rival can match its length.
    const BEFORE: &str = "before!";

    fn judged_fixture() -> (tempfile::TempDir, RootedFs, PathBuf) {
        let (root, rooted) = fixture();
        let target = root.path().join("j.txt");
        std::fs::write(&target, BEFORE).unwrap();
        (root, rooted, target)
    }

    #[test]
    fn a_judged_replace_keeps_a_file_swapped_in_while_its_body_streams() {
        let (root, rooted, target) = judged_fixture();
        let swapped = Arc::new(AtomicBool::new(false));

        let result = rooted.write_atomic_stream_judged("j.txt", AtomicWriteKind::Bytes, {
            let (target, swapped) = (target.clone(), Arc::clone(&swapped));
            move |sink: &mut dyn AtomicWriteSink| {
                // Another writer replaces the file while the body is still
                // arriving: after the judgment, long before the publish
                // point. Only a judgment taken before the body can tell.
                let rival = target.with_file_name("rival.tmp");
                std::fs::write(&rival, "rival")?;
                std::fs::rename(&rival, &target)?;
                swapped.store(true, Ordering::SeqCst);
                sink.write_chunk(b"after")
            }
        });

        assert!(fired(&swapped));
        assert!(
            matches!(result, Err(ChanError::WriteConflict { .. })),
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "rival");
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    #[test]
    fn a_judged_replace_of_the_judged_file_lands() {
        let (root, rooted, target) = judged_fixture();
        let (_guard, hook) = at_publish(&rooted, "j.txt", || {});
        rooted
            .write_atomic_stream_judged("j.txt", AtomicWriteKind::Bytes, write_chunk("after"))
            .unwrap();
        assert!(fired(&hook));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");

        let judgment = rooted.judge_file("j.txt").unwrap();
        assert_eq!(judgment.size(), 5);
        let staged = rooted
            .stage_atomic_stream("j.txt", AtomicWriteKind::Bytes, write_chunk("staged!"))
            .unwrap();
        let stat = rooted.commit_staged_judged(staged, judgment).unwrap();

        assert_eq!(stat.size, 7);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "staged!");
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    /// What another writer does to the judged file between the judgment and
    /// the publication.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum Rival {
        /// Another file of the same length and time takes the name.
        RenamedIn,
        /// The same file, longer, its time put back.
        LongerInPlace,
        /// The same file and length, another time.
        RetimedInPlace,
        Removed,
        Symlink,
        Directory,
    }

    #[cfg(unix)]
    impl Rival {
        const ALL: [Self; 6] = [
            Self::RenamedIn,
            Self::LongerInPlace,
            Self::RetimedInPlace,
            Self::Removed,
            Self::Symlink,
            Self::Directory,
        ];

        fn act(self, target: &Path) {
            use std::io::Write as _;

            let time = std::fs::metadata(target)
                .and_then(|meta| meta.modified())
                .expect("judged file's time");
            match self {
                Self::RenamedIn => {
                    let other = target.with_file_name("other.txt");
                    std::fs::write(&other, "rival!!").expect("write rival");
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&other)
                        .and_then(|file| file.set_modified(time))
                        .expect("set the rival's time");
                    std::fs::rename(&other, target).expect("rename rival in");
                }
                Self::LongerInPlace => {
                    let mut file = std::fs::OpenOptions::new()
                        .append(true)
                        .open(target)
                        .expect("open to append");
                    file.write_all(b"+").expect("append");
                    file.set_modified(time).expect("put the time back");
                }
                Self::RetimedInPlace => {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(target)
                        .expect("open to write");
                    file.write_all(b"BEFORE!").expect("rewrite");
                    file.set_modified(time - std::time::Duration::from_secs(60))
                        .expect("move the time");
                }
                Self::Removed => std::fs::remove_file(target).expect("remove"),
                Self::Symlink => {
                    std::fs::remove_file(target).expect("remove");
                    std::os::unix::fs::symlink("elsewhere", target).expect("symlink");
                }
                Self::Directory => {
                    std::fs::remove_file(target).expect("remove");
                    std::fs::create_dir(target).expect("make directory");
                }
            }
        }

        fn assert_kept(self, target: &Path) {
            let read = || std::fs::read_to_string(target).expect("read");
            match self {
                Self::RenamedIn => assert_eq!(read(), "rival!!"),
                Self::LongerInPlace => assert_eq!(read(), "before!+"),
                Self::RetimedInPlace => assert_eq!(read(), "BEFORE!"),
                Self::Removed => assert!(std::fs::symlink_metadata(target).is_err()),
                Self::Symlink => assert_eq!(
                    std::fs::read_link(target).expect("read link"),
                    Path::new("elsewhere")
                ),
                Self::Directory => assert!(std::fs::symlink_metadata(target)
                    .expect("the directory is there")
                    .is_dir()),
            }
        }

        /// Whether a regular file has the name once the rival is done.
        fn leaves_a_file(self) -> bool {
            matches!(
                self,
                Self::RenamedIn | Self::LongerInPlace | Self::RetimedInPlace
            )
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_judged_replace_keeps_whatever_has_the_name_unless_it_is_the_judged_file_unwritten() {
        for rival in Rival::ALL {
            for two_phase in [false, true] {
                let case = format!("{rival:?}, two-phase {two_phase}");
                let (root, rooted, target) = judged_fixture();
                let (_guard, hook) = at_publish(&rooted, "j.txt", {
                    let target = target.clone();
                    move || rival.act(&target)
                });

                let result = if two_phase {
                    let judgment = rooted.judge_file("j.txt").unwrap();
                    let staged = rooted
                        .stage_atomic_stream("j.txt", AtomicWriteKind::Bytes, write_chunk("mine"))
                        .unwrap();
                    rooted.commit_staged_judged(staged, judgment)
                } else {
                    rooted.write_atomic_stream_judged(
                        "j.txt",
                        AtomicWriteKind::Bytes,
                        write_chunk("mine"),
                    )
                };

                assert!(fired(&hook), "{case}");
                match &result {
                    Err(ChanError::WriteConflict { current_mtime_ns }) => {
                        assert_eq!(current_mtime_ns.is_some(), rival.leaves_a_file(), "{case}")
                    }
                    other => panic!("{case}: {other:?}"),
                }
                rival.assert_kept(&target);
                assert_eq!(temporaries(root.path()), Vec::<String>::new(), "{case}");
            }
        }
    }

    #[test]
    fn judging_a_directory_or_a_missing_name_judges_nothing() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("d")).unwrap();

        let directory = rooted.judge_file("d");
        let missing = rooted.judge_file("missing");

        assert!(
            matches!(&directory, Err(ChanError::Io(message)) if message == "not a file: d"),
            "{directory:?}"
        );
        assert!(
            matches!(missing, Err(ChanError::NotFound(_))),
            "{missing:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn judging_a_symlink_or_a_fifo_is_a_special_file_and_never_blocks() {
        let (root, rooted) = fixture();
        std::fs::write(root.path().join("file"), "x").unwrap();
        Entry::Symlink.make(&root.path().join("link"));
        let fifo = root.path().join("pipe");
        Entry::Fifo.make(&fifo);

        let link = rooted.judge_file("link");
        assert!(
            matches!(&link, Err(ChanError::SpecialFile { kind, .. }) if kind == "symlink"),
            "{link:?}"
        );

        let (sent, judged) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let rooted = &rooted;
            scope.spawn(move || {
                let _ = sent.send(rooted.judge_file("pipe"));
            });
            match judged.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(result) => assert!(
                    matches!(&result, Err(ChanError::SpecialFile { kind, .. }) if kind == "fifo"),
                    "{result:?}"
                ),
                Err(_) => {
                    // Release the open the judgment is blocked in, so the
                    // scope can end and the failure be reported.
                    let _release = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&fifo);
                    panic!("judging a FIFO blocked");
                }
            }
        });
    }

    fn digest(bytes: &[u8]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes).into()
    }

    fn live(look: Result<JudgedLook>) -> (FileStat, [u8; 32]) {
        match look {
            Ok(JudgedLook::Live { stat, sha256 }) => (stat, sha256),
            other => panic!("not live: {other:?}"),
        }
    }

    /// Put another file at `target`: the judged file's bytes, length and
    /// modification time, written beside it and renamed over it.
    fn put_twin(target: &Path) {
        let time = std::fs::metadata(target)
            .and_then(|meta| meta.modified())
            .expect("judged file's time");
        let twin = target.with_file_name("twin.txt");
        std::fs::write(&twin, BEFORE).expect("write twin");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&twin)
            .and_then(|file| file.set_modified(time))
            .expect("set the twin's time");
        std::fs::rename(&twin, target).expect("rename twin in");
    }

    /// Write `target` in place at its length with `text`, and put its
    /// modification time back, once the file system's clock has moved past
    /// every time it stamped on `target`, so the write moves its change time.
    fn rewrite_in_place(target: &Path, text: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        let time = std::fs::metadata(target)?.modified()?;
        crate::workspace::wait_until_writes_are_stamped_after(target);
        let mut file = std::fs::OpenOptions::new().write(true).open(target)?;
        file.write_all(text)?;
        file.set_modified(time)
    }

    /// Publish `text` at `rel` over the file `judgment` judged: from a
    /// staged write whose body is another text when `from_stage`, as an
    /// upload stages its bytes, and with no staged write otherwise.
    fn publish_judged_text(
        rooted: &RootedFs,
        rel: &str,
        judgment: FileJudgment,
        text: &str,
        from_stage: bool,
    ) -> std::result::Result<FileStat, fs_ops::WriteFailure> {
        if !from_stage {
            return rooted.write_text_judged_reported(rel, judgment, text);
        }
        let staged = rooted
            .stage_atomic_stream(
                rel,
                AtomicWriteKind::Bytes,
                write_chunk("the staged body, longer than any text published over it\r\n"),
            )
            .expect("stage");
        rooted.publish_staged_text_judged(staged, judgment, text)
    }

    /// A staged body of exactly the limit reads as its text; one byte over
    /// the limit is the text budget's refusal, naming the body's length;
    /// and the staged write, read twice, still publishes what it staged.
    #[test]
    fn a_staged_body_reads_as_text_within_its_limit_and_still_publishes() {
        let (root, rooted, target) = judged_fixture();
        let judgment = rooted.judge_file("j.txt").unwrap();
        let staged = rooted
            .stage_atomic_stream("j.txt", AtomicWriteKind::Bytes, write_chunk("staged!"))
            .unwrap();

        let exact = rooted.read_staged_text(&staged, 7);
        let over = rooted.read_staged_text(&staged, 6);

        assert_eq!(exact.as_deref().ok(), Some("staged!"), "{exact:?}");
        assert!(
            matches!(
                over,
                Err(ChanError::WriteTooLarge {
                    kind: "text",
                    size: 7,
                    limit: 6
                })
            ),
            "{over:?}"
        );
        rooted.commit_staged_judged(staged, judgment).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "staged!");
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    /// A staged body that is not UTF-8 is refused as non-UTF-8 bytes for an
    /// editable text file, within any limit.
    #[test]
    fn a_staged_body_that_is_not_utf8_is_not_read_as_text() {
        let (root, rooted) = fixture();
        let staged = rooted
            .stage_atomic_stream("blob.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"text, then \xff")
            })
            .unwrap();

        let read = rooted.read_staged_text(&staged, 1024);

        assert!(
            matches!(read, Err(ChanError::NonUtf8EditableText(_))),
            "{read:?}"
        );
        drop(staged);
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    /// The judged file at its name, unwritten, is live, with its stat and
    /// the digest of its bytes. Written in place at its length with its
    /// modification time put back, it is still the judged file by every
    /// mark a judgment compares (`still_holds`: the file, its length, its
    /// modification time, and not its change time, which the write moved),
    /// so it is live with the digest of its new bytes.
    #[test]
    fn a_judged_look_at_the_judged_file_unwritten_is_live() {
        let (_root, rooted, target) = judged_fixture();
        let judgment = rooted.judge_file("j.txt").unwrap();

        let unchanged = live(rooted.judged_look("j.txt", &judgment));
        assert_eq!(
            unchanged,
            (rooted.stat("j.txt").unwrap(), digest(BEFORE.as_bytes()))
        );

        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::metadata(&target).unwrap();
            (meta.ctime(), meta.ctime_nsec())
        };
        rewrite_in_place(&target, b"BEFORE!").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::metadata(&target).unwrap();
            assert_ne!((meta.ctime(), meta.ctime_nsec()), changed);
        }

        let rewritten = live(rooted.judged_look("j.txt", &judgment));
        assert_eq!(
            rewritten,
            (rooted.stat("j.txt").unwrap(), digest(b"BEFORE!"))
        );
        assert_eq!(rewritten.0.mtime_ns, unchanged.0.mtime_ns);
    }

    /// Anything but the judged file unwritten at the name is a moved look.
    /// Another file renamed in is another file, also with the judged file's
    /// bytes, length and time (a twin) or another text of its length and
    /// time; the judged file written longer with its time put back has
    /// another length, and written at its length with another time has
    /// another modification time, both of which `still_holds` compares; a
    /// removed name, a symlink and a directory hold no regular file.
    #[cfg(unix)]
    #[test]
    fn a_judged_look_is_moved_once_the_name_holds_anything_but_the_judged_file_unwritten() {
        let moved = |case: &str, act: &dyn Fn(&Path)| {
            let (_root, rooted, target) = judged_fixture();
            let judgment = rooted.judge_file("j.txt").unwrap();
            act(&target);

            let look = rooted.judged_look("j.txt", &judgment);

            assert!(matches!(look, Ok(JudgedLook::Moved)), "{case}: {look:?}");
        };
        moved("twin", &put_twin);
        for rival in Rival::ALL {
            moved(&format!("{rival:?}"), &|target| rival.act(target));
        }
    }

    /// The judged file written in place while it is read, once its bytes
    /// are read and before the second stat of its handle, at its length and
    /// with its modification time put back: the handle's two stats agree,
    /// but the last look at the name finds another change time than the
    /// first, so the bytes read are not known to be the file's and the look
    /// is moved. A look after the write, with nothing writing, is live with
    /// the new bytes.
    #[test]
    fn a_judged_look_whose_file_is_written_while_it_is_read_is_moved() {
        let (_root, rooted, target) = judged_fixture();
        let judgment = rooted.judge_file("j.txt").unwrap();
        let written = Arc::new(AtomicBool::new(false));
        let _hook = look_hooks::before_second_stat(&rooted.root().join("j.txt"), {
            let (target, written) = (target.clone(), Arc::clone(&written));
            move || {
                rewrite_in_place(&target, b"BEFORE!")?;
                written.store(true, Ordering::SeqCst);
                Ok(())
            }
        });

        let look = rooted.judged_look("j.txt", &judgment);

        assert!(fired(&written));
        assert!(matches!(look, Ok(JudgedLook::Moved)), "{look:?}");
        assert_eq!(
            live(rooted.judged_look("j.txt", &judgment)).1,
            digest(b"BEFORE!")
        );
    }

    /// A judged text publication, from a staged write that held another
    /// body and with none, leaves the file holding exactly the text with
    /// the judged file's mode, no temporary in the folder, and answers the
    /// file's stat.
    #[test]
    fn a_judged_text_publication_lands_the_text_with_the_judged_files_mode() {
        for from_stage in [true, false] {
            let case = format!("from a stage {from_stage}");
            let (root, rooted, target) = judged_fixture();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
            }
            let judgment = rooted.judge_file("j.txt").unwrap();

            let stat = publish_judged_text(&rooted, "j.txt", judgment, "merged\n", from_stage)
                .unwrap_or_else(|failure| panic!("{case}: {failure:?}"));

            assert_eq!(
                (
                    std::fs::read_to_string(&target).unwrap(),
                    stat,
                    temporaries(root.path())
                ),
                (
                    "merged\n".to_string(),
                    rooted.stat("j.txt").unwrap(),
                    Vec::<String>::new()
                ),
                "{case}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&target).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o640, "{case}");
            }
        }
    }

    /// The judged file swapped at the publish point for a twin, another
    /// file with its bytes, length and time: the publication is the write
    /// conflict naming the twin's time, nothing of the text can be at the
    /// name, the twin is kept untouched and the temporary is gone.
    #[test]
    fn a_judged_text_publication_over_a_swapped_file_publishes_nothing() {
        for from_stage in [true, false] {
            let case = format!("from a stage {from_stage}");
            let (root, rooted, target) = judged_fixture();
            let judgment = rooted.judge_file("j.txt").unwrap();
            let twin = Arc::new(std::sync::Mutex::new(None));
            let (_guard, hook) = at_publish(&rooted, "j.txt", {
                let (target, twin) = (target.clone(), Arc::clone(&twin));
                move || {
                    put_twin(&target);
                    *twin.lock().unwrap() = Some(std::fs::metadata(&target).unwrap());
                }
            });

            let failed =
                publish_judged_text(&rooted, "j.txt", judgment, "mine", from_stage).unwrap_err();

            assert!(fired(&hook), "{case}");
            assert!(
                matches!(
                    failed.error,
                    ChanError::WriteConflict {
                        current_mtime_ns: Some(_)
                    }
                ),
                "{case}: {:?}",
                failed.error
            );
            assert_eq!(failed.published, fs_ops::Published::No, "{case}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), BEFORE, "{case}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let twin = twin.lock().unwrap().clone().expect("the twin's metadata");
                let now = std::fs::metadata(&target).unwrap();
                assert_eq!(
                    (now.ino(), now.ctime(), now.ctime_nsec()),
                    (twin.ino(), twin.ctime(), twin.ctime_nsec()),
                    "{case}: the twin is untouched"
                );
            }
            assert_eq!(temporaries(root.path()), Vec::<String>::new(), "{case}");
        }
    }

    /// The folder the temporary was made in renamed aside at the publish
    /// point, and another folder made at its name: nothing is published in
    /// either folder, the write conflict says nothing of the text can be at
    /// the name, and the temporary is removed where it was made.
    #[cfg(unix)]
    #[test]
    fn a_judged_text_publication_whose_folder_was_replaced_publishes_nothing() {
        for from_stage in [true, false] {
            let case = format!("from a stage {from_stage}");
            let (root, rooted) = fixture();
            let (sub, aside) = (root.path().join("sub"), root.path().join("aside"));
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(sub.join("j.txt"), BEFORE).unwrap();
            let judgment = rooted.judge_file("sub/j.txt").unwrap();
            let (_guard, hook) = at_publish(&rooted, "sub/j.txt", {
                let (sub, aside) = (sub.clone(), aside.clone());
                move || {
                    std::fs::rename(&sub, &aside).expect("move the folder aside");
                    std::fs::create_dir(&sub).expect("make another folder");
                }
            });

            let failed = publish_judged_text(&rooted, "sub/j.txt", judgment, "mine", from_stage)
                .unwrap_err();

            assert!(fired(&hook), "{case}");
            assert!(
                matches!(
                    failed.error,
                    ChanError::WriteConflict {
                        current_mtime_ns: None
                    }
                ),
                "{case}: {:?}",
                failed.error
            );
            assert_eq!(failed.published, fs_ops::Published::No, "{case}");
            let in_new_folder = std::fs::read_dir(&sub).unwrap().count();
            assert_eq!(
                (
                    std::fs::read_to_string(aside.join("j.txt")).unwrap(),
                    temporaries(&aside),
                    in_new_folder
                ),
                (BEFORE.to_string(), Vec::<String>::new(), 0),
                "{case}"
            );
        }
    }

    /// On Windows the folder cannot be replaced at the publish point: the
    /// publisher holds its temporary open in it, and NTFS refuses to rename
    /// a folder with an open handle inside (`ERROR_SHARING_VIOLATION`, 32).
    /// The rename is refused there, and the judged publication then lands
    /// whole: the new text at the name, no temporary left, nothing aside.
    #[cfg(windows)]
    #[test]
    fn a_judged_text_publication_whose_folder_was_replaced_publishes_nothing() {
        for from_stage in [true, false] {
            let case = format!("from a stage {from_stage}");
            let (root, rooted) = fixture();
            let (sub, aside) = (root.path().join("sub"), root.path().join("aside"));
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(sub.join("j.txt"), BEFORE).unwrap();
            let judgment = rooted.judge_file("sub/j.txt").unwrap();
            let renamed = Arc::new(std::sync::Mutex::new(None));
            let (_guard, hook) = at_publish(&rooted, "sub/j.txt", {
                let (sub, aside, renamed) = (sub.clone(), aside.clone(), Arc::clone(&renamed));
                move || {
                    *renamed.lock().unwrap() = Some(std::fs::rename(&sub, &aside));
                }
            });

            let stat = publish_judged_text(&rooted, "sub/j.txt", judgment, "mine", from_stage)
                .unwrap_or_else(|failure| panic!("{case}: {failure:?}"));

            assert!(fired(&hook), "{case}");
            let rename = renamed.lock().unwrap().take();
            assert!(
                matches!(
                    &rename,
                    Some(Err(refused)) if refused.raw_os_error() == Some(32)
                        || refused.kind() == std::io::ErrorKind::PermissionDenied
                ),
                "{case}: the rename at the publish point: {rename:?}"
            );
            assert_eq!(
                (
                    std::fs::read_to_string(sub.join("j.txt")).unwrap(),
                    stat,
                    temporaries(&sub),
                    aside.exists()
                ),
                (
                    "mine".to_string(),
                    rooted.stat("sub/j.txt").unwrap(),
                    Vec::<String>::new(),
                    false
                ),
                "{case}"
            );
        }
    }

    /// The checks a conditional text write makes of its text come first: a
    /// text over the budget of a write over the judged file, and a name
    /// that is not editable text, are refused with nothing published, the
    /// file kept and the temporary removed.
    #[test]
    fn a_judged_text_publication_refused_by_its_checks_publishes_nothing() {
        for from_stage in [true, false] {
            let case = format!("from a stage {from_stage}");
            let (root, rooted, target) = judged_fixture();
            let judgment = rooted.judge_file("j.txt").unwrap();
            let too_long = "x".repeat(crate::TEXT_WRITE_LIMIT as usize + 1);

            let failed =
                publish_judged_text(&rooted, "j.txt", judgment, &too_long, from_stage).unwrap_err();

            assert!(
                matches!(
                    failed.error,
                    ChanError::WriteTooLarge {
                        kind: "text",
                        limit: crate::TEXT_WRITE_LIMIT,
                        ..
                    }
                ),
                "{case}: {:?}",
                failed.error
            );
            assert_eq!(failed.published, fs_ops::Published::No, "{case}");
            assert_eq!(std::fs::read_to_string(&target).unwrap(), BEFORE, "{case}");

            let blob = root.path().join("blob.bin");
            std::fs::write(&blob, b"\x00\x01\x02\xff").unwrap();
            let judgment = rooted.judge_file("blob.bin").unwrap();

            let failed =
                publish_judged_text(&rooted, "blob.bin", judgment, "text", from_stage).unwrap_err();

            assert!(
                matches!(failed.error, ChanError::NotEditableText(_)),
                "{case}: {:?}",
                failed.error
            );
            assert_eq!(failed.published, fs_ops::Published::No, "{case}");
            assert_eq!(
                (std::fs::read(&blob).unwrap(), temporaries(root.path())),
                (b"\x00\x01\x02\xff".to_vec(), Vec::<String>::new()),
                "{case}"
            );
        }
    }

    /// The publication call made to fail at the durability seam, which
    /// answers for that call: the name may hold the text as far as the
    /// write can tell, the file is as it was and the temporary is removed.
    #[cfg(unix)]
    #[test]
    fn a_judged_text_publication_whose_rename_fails_may_have_published() {
        use crate::fs_ops::durability_hooks::{self, Op};

        let (root, rooted, target) = judged_fixture();
        let judgment = rooted.judge_file("j.txt").unwrap();
        let staged = rooted
            .stage_atomic_stream("j.txt", AtomicWriteKind::Bytes, write_chunk("staged"))
            .unwrap();
        let (on, folder) = (
            std::thread::current().id(),
            durability_hooks::node(root.path()).unwrap(),
        );
        let _failing = durability_hooks::observe(move |op| match op {
            Op::Publish { dir, .. } if *dir == folder && std::thread::current().id() == on => {
                Err(std::io::Error::other("injected rename failure"))
            }
            _ => Ok(()),
        });

        let failed = rooted
            .publish_staged_text_judged(staged, judgment, "mine")
            .unwrap_err();

        assert!(
            failed.error.to_string().contains("injected rename failure"),
            "{:?}",
            failed.error
        );
        assert_eq!(
            (
                failed.published,
                std::fs::read_to_string(&target).unwrap(),
                temporaries(root.path())
            ),
            (fs_ops::Published::Unknown, BEFORE.to_string(), Vec::new())
        );
    }

    /// A judged text publication syncs, after its publication call, the
    /// file's folder and then every directory above it up to and with the
    /// root, nearest first, as the reported conditional write does.
    #[cfg(unix)]
    #[test]
    fn a_judged_text_publication_syncs_every_folder_up_to_the_root() {
        use crate::fs_ops::durability_hooks::{self, Op};
        use std::sync::Mutex;

        for from_stage in [true, false] {
            let (root, rooted) = fixture();
            let (a, b) = (root.path().join("a"), root.path().join("a/b"));
            std::fs::create_dir_all(&b).unwrap();
            std::fs::write(b.join("j.txt"), BEFORE).unwrap();
            let judgment = rooted.judge_file("a/b/j.txt").unwrap();
            let on = std::thread::current().id();
            let ops = Arc::new(Mutex::new(Vec::new()));
            let observing = durability_hooks::observe({
                let ops = Arc::clone(&ops);
                move |op| {
                    if std::thread::current().id() == on {
                        ops.lock().unwrap().push(op.clone());
                    }
                    Ok(())
                }
            });

            publish_judged_text(&rooted, "a/b/j.txt", judgment, "mine", from_stage).unwrap();

            drop(observing);
            let ops = ops.lock().unwrap().clone();
            let at = ops
                .iter()
                .position(|op| matches!(op, Op::Publish { .. }))
                .unwrap_or_else(|| panic!("no publication call among {ops:?}"));
            let node = |path: &Path| durability_hooks::node(path).unwrap();
            assert_eq!(
                ops[at..].to_vec(),
                vec![
                    Op::Publish {
                        dir: node(&b),
                        leaf: "j.txt".into()
                    },
                    Op::SyncDir(node(&b)),
                    Op::SyncDir(node(&a)),
                    Op::SyncDir(node(root.path())),
                ],
                "from a stage {from_stage}"
            );
        }
    }

    /// The operations the durability seam meets on this thread from now
    /// until the guard drops; with `fail_syncs`, every file sync it meets
    /// fails.
    #[cfg(unix)]
    fn seam(
        fail_syncs: bool,
    ) -> (
        fs_ops::durability_hooks::ObserverGuard,
        Arc<std::sync::Mutex<Vec<fs_ops::durability_hooks::Op>>>,
    ) {
        use fs_ops::durability_hooks::{self, Op};
        let on = std::thread::current().id();
        let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
        let guard = durability_hooks::observe({
            let ops = Arc::clone(&ops);
            move |op| {
                if std::thread::current().id() != on {
                    return Ok(());
                }
                ops.lock().unwrap().push(op.clone());
                match op {
                    Op::SyncFile(_) if fail_syncs => {
                        Err(std::io::Error::other("injected temporary sync failure"))
                    }
                    _ => Ok(()),
                }
            }
        });
        (guard, ops)
    }

    /// The file syncs among `ops`, and how many of them came before its
    /// first publication call, `None` where it made none.
    #[cfg(unix)]
    fn file_syncs(ops: &[fs_ops::durability_hooks::Op]) -> (usize, Option<usize>) {
        use fs_ops::durability_hooks::Op;
        let syncs = |ops: &[Op]| {
            ops.iter()
                .filter(|op| matches!(op, Op::SyncFile(_)))
                .count()
        };
        let before = ops
            .iter()
            .position(|op| matches!(op, Op::Publish { .. }))
            .map(|at| syncs(&ops[..at]));
        (syncs(ops), before)
    }

    /// Run `commit` under the durability seam, and answer the size of the
    /// file it published, the file syncs the seam met and how many of them
    /// came before the publication call.
    #[cfg(unix)]
    fn commit_syncs(
        commit: impl FnOnce() -> Result<FileStat>,
    ) -> (std::result::Result<u64, String>, usize, Option<usize>) {
        let (guard, ops) = seam(false);
        let committed = commit();
        drop(guard);
        let (syncs, before) = file_syncs(&ops.lock().unwrap());
        (
            committed
                .map(|stat| stat.size)
                .map_err(|error| format!("{error:?}")),
            syncs,
            before,
        )
    }

    /// A staged write never synced ahead of its commit is synced by the
    /// commit, once, before its publication call, and the durability seam
    /// meets that sync: a replace, a create and a judged replace.
    #[cfg(unix)]
    #[test]
    fn a_stage_never_synced_ahead_is_synced_once_by_its_commit() {
        const BYTES: AtomicWriteKind = AtomicWriteKind::Bytes;
        let (root, rooted) = fixture();
        std::fs::write(root.path().join("r.bin"), "before").unwrap();
        std::fs::write(root.path().join("j.bin"), "before").unwrap();
        let replace = rooted
            .stage_atomic_stream("r.bin", BYTES, write_chunk("mine"))
            .unwrap();
        let create = rooted
            .stage_create_stream("c.bin", BYTES, write_chunk("mine"))
            .unwrap();
        let judgment = rooted.judge_file("j.bin").unwrap();
        let judged = rooted
            .stage_atomic_stream("j.bin", BYTES, write_chunk("mine"))
            .unwrap();

        let answers = [
            commit_syncs(|| rooted.commit_staged(replace, fs_ops::Publication::Replace)),
            commit_syncs(|| rooted.commit_staged(create, fs_ops::Publication::CreateNew)),
            commit_syncs(|| rooted.commit_staged_judged(judged, judgment)),
        ];

        assert_eq!(
            answers,
            [
                (Ok(4), 1, Some(1)),
                (Ok(4), 1, Some(1)),
                (Ok(4), 1, Some(1))
            ],
            "(the size published, the file syncs, those before the publication) for a \
             replace, a create and a judged replace"
        );
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
    }

    /// What a replacing commit answers when the file it replaces left its
    /// name, or the name holds a folder or a link, between the staging and
    /// the commit: a plain replace takes the name where nothing is and over
    /// a link, and fails over a folder; a judged replace keeps whatever is
    /// at the name and is the write conflict. No temporary is left.
    #[cfg(unix)]
    #[test]
    fn a_replacing_commit_answers_for_a_target_gone_or_of_another_kind() {
        let mut answers = Vec::new();
        for judged in [false, true] {
            for then in ["gone", "folder", "link"] {
                let (root, rooted) = fixture();
                let target = root.path().join("t.bin");
                std::fs::write(&target, "before").unwrap();
                let judgment = judged.then(|| rooted.judge_file("t.bin").unwrap());
                let staged = rooted
                    .stage_atomic_stream("t.bin", AtomicWriteKind::Bytes, write_chunk("mine"))
                    .unwrap();
                std::fs::remove_file(&target).unwrap();
                match then {
                    "folder" => std::fs::create_dir(&target).unwrap(),
                    "link" => std::os::unix::fs::symlink("elsewhere", &target).unwrap(),
                    _ => {}
                }

                let result = match judgment {
                    Some(judgment) => rooted.commit_staged_judged(staged, judgment),
                    None => rooted.commit_staged(staged, fs_ops::Publication::Replace),
                };

                let at_name = match std::fs::symlink_metadata(&target) {
                    Err(_) => "nothing".to_string(),
                    Ok(meta) if meta.is_dir() => "a folder".to_string(),
                    Ok(meta) if meta.file_type().is_symlink() => "a link".to_string(),
                    Ok(_) => std::fs::read_to_string(&target).unwrap(),
                };
                answers.push((
                    judged,
                    then,
                    result
                        .map(|stat| stat.size)
                        .map_err(|error| format!("{error:?}")),
                    at_name,
                    temporaries(root.path()),
                ));
            }
        }
        let conflict = || Err("WriteConflict { current_mtime_ns: None }".to_string());
        let none = Vec::<String>::new;
        assert_eq!(
            answers,
            vec![
                (false, "gone", Ok(4), "mine".to_string(), none()),
                (
                    false,
                    "folder",
                    Err("Io(\"Is a directory (os error 21)\")".to_string()),
                    "a folder".to_string(),
                    none()
                ),
                (false, "link", Ok(4), "mine".to_string(), none()),
                (true, "gone", conflict(), "nothing".to_string(), none()),
                (true, "folder", conflict(), "a folder".to_string(), none()),
                (true, "link", conflict(), "a link".to_string(), none()),
            ],
            "(judged, the target then, the answer, what the name holds, the temporaries)"
        );
    }

    /// Every name under `dir`, by its path there, found without following a
    /// link and without opening anything but folders, so a tree holding a
    /// FIFO or a link that leads nowhere can be listed.
    fn names_under(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next).expect("read dir") {
                let path = entry.expect("entry").path();
                let rel = path.strip_prefix(dir).expect("under the dir");
                out.push(fs_ops::rel_path_text(rel));
                if std::fs::symlink_metadata(&path).expect("look").is_dir() {
                    pending.push(path);
                }
            }
        }
        out.sort();
        out
    }

    /// The answer `rooted` gives `rel` as the folder look's two fields.
    fn folders(rooted: &RootedFs, rel: &str) -> (String, Vec<String>) {
        let found = rooted.missing_folders(rel).expect("look at the folders");
        (found.existing, found.missing)
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// The folder look names the deepest folder above a path that exists,
    /// the root as the empty path, and the missing ones below it,
    /// shallowest first, and leaves the tree as it found it.
    #[test]
    fn the_folder_look_names_the_deepest_folder_and_the_missing_ones_shallowest_first() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("a")).unwrap();
        let before = names_under(root.path());

        let answers = [
            folders(&rooted, "a/b/c/d/x.md"),
            folders(&rooted, "a/x.md"),
            folders(&rooted, "x.md"),
            folders(&rooted, "b/c/x.md"),
        ];

        assert_eq!(
            answers,
            [
                ("a".to_string(), strings(&["a/b", "a/b/c", "a/b/c/d"])),
                ("a".to_string(), Vec::new()),
                (String::new(), Vec::new()),
                (String::new(), strings(&["b", "b/c"])),
            ]
        );
        assert_eq!(names_under(root.path()), before, "the look made nothing");
    }

    /// A file on the way is no missing folder: the folder look answers an
    /// error, on Unix the one the staged write of the same path answers,
    /// and makes nothing.
    #[test]
    fn the_folder_look_answers_a_file_on_the_way_as_an_error() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::write(root.path().join("a/f"), "theirs").unwrap();
        let before = names_under(root.path());
        for rel in ["a/f/x.md", "a/f/b/x.md"] {
            let looked = rooted.missing_folders(rel);
            assert!(
                looked.is_err() && !matches!(looked, Err(ChanError::NotFound(_))),
                "{rel}: {looked:?}"
            );
            #[cfg(unix)]
            {
                let staged = rooted
                    .stage_atomic_stream(rel, AtomicWriteKind::Bytes, write_chunk("mine"))
                    .map(drop);
                assert_eq!(format!("{:?}", looked.map(drop)), format!("{staged:?}"));
            }
        }
        assert_eq!(names_under(root.path()), before);
        assert_eq!(
            std::fs::read_to_string(root.path().join("a/f")).unwrap(),
            "theirs"
        );
    }

    /// Anything on the way that is neither a folder nor missing (a link
    /// that leads nowhere, one out of the root, one to a file, a FIFO) is
    /// the error both staged writes of the same path answer for it, never a
    /// missing folder, and the look makes nothing, there or outside.
    #[cfg(unix)]
    #[test]
    fn the_folder_look_answers_what_a_staged_write_answers_for_a_link_or_a_fifo_on_the_way() {
        let (root, rooted) = fixture();
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(root.path().join("f"), "theirs").unwrap();
        std::os::unix::fs::symlink("nowhere", root.path().join("dangling")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escaping")).unwrap();
        std::os::unix::fs::symlink("f", root.path().join("to-file")).unwrap();
        Entry::Fifo.make(&root.path().join("fifo"));
        let before = names_under(root.path());
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for on_the_way in ["dangling", "escaping", "to-file", "fifo"] {
            for rel in [format!("{on_the_way}/x.md"), format!("{on_the_way}/b/x.md")] {
                let looked = format!("{:?}", rooted.missing_folders(&rel).map(drop));
                let staged = rooted
                    .stage_atomic_stream(&rel, AtomicWriteKind::Bytes, write_chunk("mine"))
                    .map(drop);
                let created = rooted
                    .stage_create_stream(&rel, AtomicWriteKind::Bytes, write_chunk("mine"))
                    .map(drop);
                assert!(
                    looked.starts_with("Err(") && !looked.starts_with("Err(NotFound"),
                    "{rel}: {looked}"
                );
                answers.push((rel.clone(), looked.clone(), looked));
                expected.push((rel, format!("{staged:?}"), format!("{created:?}")));
            }
        }
        assert_eq!(
            answers, expected,
            "(the path, the stage's answer, the create stage's answer)"
        );
        assert_eq!(names_under(root.path()), before);
        assert_eq!(names_under(outside.path()), Vec::<String>::new());
    }

    /// A symlink inside the root to a folder is a folder on the way, as the
    /// facade's writes follow it, and the answers spell the path through it.
    #[cfg(unix)]
    #[test]
    fn the_folder_look_counts_a_link_to_a_folder_inside_the_root_as_existing() {
        let (root, rooted) = fixture();
        std::fs::create_dir_all(root.path().join("real/sub")).unwrap();
        std::os::unix::fs::symlink("real/sub", root.path().join("link")).unwrap();
        std::os::unix::fs::symlink("sub", root.path().join("real/again")).unwrap();

        let answers = [
            folders(&rooted, "link/x.md"),
            folders(&rooted, "link/new/x.md"),
            folders(&rooted, "real/again/new/deeper/x.md"),
        ];

        assert_eq!(
            answers,
            [
                ("link".to_string(), Vec::new()),
                ("link".to_string(), strings(&["link/new"])),
                (
                    "real/again".to_string(),
                    strings(&["real/again/new", "real/again/new/deeper"])
                ),
            ]
        );
    }

    /// The folder `make_folder` made, or the panic naming what it answered.
    fn owned(rooted: &RootedFs, rel: &str) -> OwnedFolder {
        match rooted.make_folder(rel) {
            Ok(MadeFolder::Made(owned)) => owned,
            other => panic!("{rel}: {other:?}"),
        }
    }

    /// The exclusive `mkdir` owns the folder it makes and nothing it finds:
    /// a second call finds a directory and owns nothing; a file at the name
    /// is the taken name and stays a file; a missing parent is not found
    /// and nothing is made.
    #[test]
    fn an_exclusive_mkdir_owns_the_folder_it_makes_and_nothing_it_finds() {
        let (root, rooted) = fixture();
        std::fs::write(root.path().join("f"), "theirs").unwrap();

        let made = owned(&rooted, "a");
        let again = rooted.make_folder("a");
        let nested = owned(&rooted, "a/b");
        let on_a_file = rooted.make_folder("f");
        let before = names_under(root.path());
        let no_parent = rooted.make_folder("gone/c");

        assert_eq!((made.path(), nested.path()), ("a", "a/b"));
        assert!(root.path().join("a/b").is_dir());
        assert!(
            matches!(again, Ok(MadeFolder::AlreadyADirectory)),
            "{again:?}"
        );
        assert_taken(&on_a_file, "f");
        assert_eq!(
            std::fs::read_to_string(root.path().join("f")).unwrap(),
            "theirs"
        );
        assert!(
            matches!(&no_parent, Err(ChanError::NotFound(message)) if message == "not found: gone"),
            "{no_parent:?}"
        );
        assert_eq!(
            names_under(root.path()),
            before,
            "a missing parent makes nothing"
        );
    }

    /// A taken name is judged as the folder look judges a folder on the
    /// way: a link inside the root to a directory is a directory, owning
    /// nothing; a link that leads nowhere is the taken name, kept, with
    /// nothing made where it leads.
    #[cfg(unix)]
    #[test]
    fn an_exclusive_mkdir_judges_a_taken_name_as_the_folder_look_judges_it() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.path().join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.path().join("dangling")).unwrap();
        let before = names_under(root.path());

        let linked = rooted.make_folder("link");
        let dangling = rooted.make_folder("dangling");

        assert!(
            matches!(linked, Ok(MadeFolder::AlreadyADirectory)),
            "{linked:?}"
        );
        assert_taken(&dangling, "dangling");
        assert_eq!(names_under(root.path()), before);
        assert_eq!(
            std::fs::read_link(root.path().join("dangling")).unwrap(),
            Path::new("nowhere")
        );
    }

    /// A link out of the root at the name is a taken name like any entry
    /// that is not a folder, as `create_dir_new` answers a taken leaf,
    /// though the folder look judges it the escape on the way: the link is
    /// kept and nothing is made where it leads.
    #[cfg(unix)]
    #[test]
    fn an_exclusive_mkdir_answers_a_link_out_of_the_root_as_a_taken_name() {
        let (root, rooted) = fixture();
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), root.path().join("escaping")).unwrap();
        let before = names_under(root.path());

        let escaping = rooted.make_folder("escaping");

        assert_taken(&escaping, "escaping");
        assert_eq!(names_under(root.path()), before);
        assert_eq!(names_under(outside.path()), Vec::<String>::new());
        assert_eq!(
            std::fs::read_link(root.path().join("escaping")).unwrap(),
            outside.path()
        );
    }

    /// Threads racing one exclusive `mkdir` make one owner: exactly one of
    /// them is answered the folder, and every other finds a directory.
    #[test]
    fn racing_exclusive_mkdirs_of_one_path_make_one_owner() {
        const RACERS: usize = 8;
        let (_root, rooted) = fixture();
        for round in 0..16 {
            let rel = format!("race{round}");
            let start = std::sync::Barrier::new(RACERS);
            let answers: Vec<Result<MadeFolder>> = std::thread::scope(|scope| {
                let racers: Vec<_> = (0..RACERS)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            rooted.make_folder(&rel)
                        })
                    })
                    .collect();
                racers
                    .into_iter()
                    .map(|racer| racer.join().expect("racer"))
                    .collect()
            });
            let made = answers
                .iter()
                .filter(|answer| matches!(answer, Ok(MadeFolder::Made(_))))
                .count();
            let found = answers
                .iter()
                .filter(|answer| matches!(answer, Ok(MadeFolder::AlreadyADirectory)))
                .count();
            assert_eq!((made, found), (1, RACERS - 1), "{rel}: {answers:?}");
        }
    }

    /// A create, among those that make their entry in a folder that must
    /// already exist, with a root look of its own.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum ExistingCreate {
        Folder,
        EmptyText,
        Text,
    }

    /// An exclusive `mkdir` and a text create into an existing folder make
    /// nothing once the root path no longer names the root handle they
    /// resolved: a root renamed aside at the publish step, with a new
    /// directory made at its path, gains nothing and loses nothing, and the
    /// new directory stays empty. The answer is the root's loss, or, where
    /// the root has taken up the new directory's handle as for a remount,
    /// the write conflict, as `create_dir_new` answers.
    #[cfg(unix)]
    #[test]
    fn an_exclusive_mkdir_or_a_create_in_an_existing_folder_whose_root_is_replaced_makes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for create in [
            ExistingCreate::Folder,
            ExistingCreate::EmptyText,
            ExistingCreate::Text,
        ] {
            for rel in ["new.md", "notes/new.md"] {
                for adopt in [false, true] {
                    let parent = tempfile::tempdir().expect("tempdir");
                    let root = parent.path().join("ws");
                    std::fs::create_dir_all(root.join("notes")).expect("make the root");
                    let before = tree(&root);
                    let rooted =
                        Arc::new(RootedFs::open(root.clone(), 1 << 20).expect("open rooted fs"));
                    let moved = parent.path().join("moved");
                    let swapped = Arc::new(AtomicBool::new(false));
                    let _guard = judged_publish_hooks::set(&root.join(rel), {
                        let (rooted, moved) = (Arc::clone(&rooted), moved.clone());
                        let swapped = Arc::clone(&swapped);
                        move || {
                            replace_root(&rooted, &moved, adopt);
                            swapped.store(true, Ordering::SeqCst);
                        }
                    });

                    let result = match create {
                        ExistingCreate::Folder => rooted.make_folder(rel).map(drop),
                        ExistingCreate::EmptyText => rooted.create_text_in_existing(rel, ""),
                        ExistingCreate::Text => rooted.create_text_in_existing(rel, "mine"),
                    };

                    let answer = match &result {
                        Err(ChanError::WorkspaceRootMissing(path)) if *path == root => {
                            "root missing".to_string()
                        }
                        Err(ChanError::WriteConflict { .. }) => "write conflict".to_string(),
                        other => format!("{other:?}"),
                    };
                    answers.push((
                        create,
                        rel,
                        adopt,
                        fired(&swapped),
                        answer,
                        tree(&moved),
                        tree(&root),
                    ));
                    expected.push((
                        create,
                        rel,
                        adopt,
                        true,
                        if adopt {
                            "write conflict"
                        } else {
                            "root missing"
                        }
                        .to_string(),
                        before,
                        Vec::new(),
                    ));
                }
            }
        }
        assert_eq!(
            answers, expected,
            "(the create, its path, the new root adopted, the swap ran, the answer, the moved \
             tree, the tree at the root path)"
        );
    }

    /// What a removal of an owned folder answered, by a short name.
    fn removal(removal: FolderRemoval) -> String {
        match removal {
            FolderRemoval::Removed => "removed".to_string(),
            FolderRemoval::Kept(FolderKept::Gone) => "kept, gone".to_string(),
            FolderRemoval::Kept(FolderKept::Replaced) => "kept, replaced".to_string(),
            FolderRemoval::Kept(FolderKept::NotEmpty) => "kept, not empty".to_string(),
            FolderRemoval::Kept(FolderKept::Failed(error)) => format!("kept, failed: {error}"),
        }
    }

    /// An owned folder is removed only while its path holds the very folder
    /// made and it is empty; every other folder is kept untouched and the
    /// answer says why: one that gained a child, one renamed away, one
    /// whose name another empty folder took, and one whose name a file took.
    #[test]
    fn an_owned_folder_is_removed_only_while_its_path_holds_it_empty() {
        let (root, rooted) = fixture();
        let at = |rel: &str| root.path().join(rel);
        let empty = owned(&rooted, "empty");
        let filled = owned(&rooted, "filled");
        std::fs::write(at("filled/child"), "theirs").unwrap();
        let moved = owned(&rooted, "moved");
        std::fs::rename(at("moved"), at("moved-aside")).unwrap();
        let replaced = owned(&rooted, "replaced");
        std::fs::rename(at("replaced"), at("replaced-aside")).unwrap();
        std::fs::create_dir(at("replaced")).unwrap();
        let filed = owned(&rooted, "filed");
        std::fs::remove_dir(at("filed")).unwrap();
        std::fs::write(at("filed"), "theirs").unwrap();

        let answers: Vec<String> = [&empty, &filled, &moved, &replaced, &filed]
            .into_iter()
            .map(|owned| removal(rooted.remove_owned_folder(owned)))
            .collect();

        assert_eq!(
            answers,
            [
                "removed",
                "kept, not empty",
                "kept, gone",
                "kept, replaced",
                "kept, replaced"
            ]
        );
        assert_eq!(
            names_under(root.path()),
            [
                "filed",
                "filled",
                "filled/child",
                "moved-aside",
                "replaced",
                "replaced-aside"
            ]
        );
        assert_eq!(std::fs::read_to_string(at("filed")).unwrap(), "theirs");
    }

    /// Open a stage of `rel` in its existing folder, as a create where
    /// `create` says so, else as a write that may replace.
    fn open_stage(rooted: &RootedFs, rel: &str, create: bool) -> Result<OpenStage> {
        if create {
            rooted.open_create_stage_in_existing(rel, AtomicWriteKind::Bytes)
        } else {
            rooted.open_stage_in_existing(rel, AtomicWriteKind::Bytes)
        }
    }

    /// Open, feed "mine" into and commit a stage of `rel` in its existing
    /// folder, as a create or as a replace.
    fn open_feed_commit(rooted: &RootedFs, rel: &str, create: bool) -> Result<FileStat> {
        let open = open_stage(rooted, rel, create)?;
        let staged = rooted.feed_stage(open, write_chunk("mine"))?;
        let publication = if create {
            fs_ops::Publication::CreateNew
        } else {
            fs_ops::Publication::Replace
        };
        rooted.commit_staged(staged, publication)
    }

    /// A stage opened in an existing folder, fed and committed, lands as the
    /// staged write lands: the same bytes, the same shape of stat and, over
    /// a file, the same mode, as a replace and as a create, with no
    /// temporary left.
    #[test]
    fn an_opened_and_fed_stage_lands_as_the_staged_write_does() {
        const BYTES: AtomicWriteKind = AtomicWriteKind::Bytes;
        let (root, rooted) = fixture();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        for name in ["old.bin", "new.bin"] {
            std::fs::write(dir.join(name), "before").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o640))
                    .unwrap();
            }
        }
        let shape = |stat: FileStat| (stat.size, stat.is_dir, stat.mtime_ns.is_some());
        let landed = |name: &str| {
            let meta = std::fs::metadata(dir.join(name)).unwrap();
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt as _;
                meta.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = u32::from(meta.permissions().readonly());
            (std::fs::read_to_string(dir.join(name)).unwrap(), mode)
        };

        let replaced_old = rooted
            .stage_atomic_stream("dir/old.bin", BYTES, write_chunk("mine"))
            .and_then(|staged| rooted.commit_staged(staged, fs_ops::Publication::Replace))
            .unwrap();
        let replaced_new = open_feed_commit(&rooted, "dir/new.bin", false).unwrap();
        let created_old = rooted
            .stage_create_stream("dir/old-c.bin", BYTES, write_chunk("mine"))
            .and_then(|staged| rooted.commit_staged(staged, fs_ops::Publication::CreateNew))
            .unwrap();
        let created_new = open_feed_commit(&rooted, "dir/new-c.bin", true).unwrap();

        assert_eq!(shape(replaced_new), shape(replaced_old));
        assert_eq!(shape(created_new), shape(created_old));
        assert_eq!(landed("new.bin"), landed("old.bin"));
        assert_eq!(landed("new-c.bin"), landed("old-c.bin"));
        assert_eq!(landed("new.bin").0, "mine");
        assert_eq!(temporaries(&dir), Vec::<String>::new());
    }

    /// Right after it opens, and before any feed, a stage's temporary is in
    /// the folder its path names, and the file it may replace is as it was;
    /// fed and committed, each lands.
    #[test]
    fn an_opened_stage_holds_its_temporary_in_the_folder_before_any_feed() {
        let (root, rooted) = fixture();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("r.bin"), "before").unwrap();

        let replace = open_stage(&rooted, "dir/r.bin", false).unwrap();
        let after_one = temporaries(&dir).len();
        let create = open_stage(&rooted, "dir/c.bin", true).unwrap();
        let after_two = temporaries(&dir).len();

        assert_eq!((after_one, after_two), (1, 2));
        assert_eq!(temporaries(root.path()), Vec::<String>::new());
        assert_eq!(
            std::fs::read_to_string(dir.join("r.bin")).unwrap(),
            "before"
        );
        assert!(std::fs::symlink_metadata(dir.join("c.bin")).is_err());
        let replaced = rooted.feed_stage(replace, write_chunk("mine")).unwrap();
        let created = rooted.feed_stage(create, write_chunk("mine")).unwrap();
        rooted
            .commit_staged(replaced, fs_ops::Publication::Replace)
            .unwrap();
        rooted
            .commit_staged(created, fs_ops::Publication::CreateNew)
            .unwrap();
        assert_eq!(names_under(root.path()), ["dir", "dir/c.bin", "dir/r.bin"]);
        assert_eq!(std::fs::read_to_string(dir.join("r.bin")).unwrap(), "mine");
    }

    /// An open stage dropped unfed leaves no temporary, and a failed feed
    /// removes its temporary too.
    #[test]
    fn an_open_stage_dropped_unfed_leaves_no_temporary() {
        let (root, rooted) = fixture();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();

        drop(open_stage(&rooted, "dir/a.bin", false).unwrap());
        drop(open_stage(&rooted, "dir/b.bin", true).unwrap());
        let open = open_stage(&rooted, "dir/c.bin", true).unwrap();
        let failed = rooted.feed_stage(open, |_| Err(ChanError::Io("the feed failed".into())));

        assert!(
            matches!(&failed, Err(ChanError::Io(message)) if message == "the feed failed"),
            "{failed:?}"
        );
        assert_eq!(names_under(root.path()), ["dir"]);
    }

    /// A stage opened where its folder is missing is not found, naming that
    /// folder, and nothing is made: neither the folders on the way nor a
    /// temporary.
    #[test]
    fn an_open_stage_in_a_missing_folder_answers_not_found_and_makes_nothing() {
        let (root, rooted) = fixture();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        let before = names_under(root.path());

        let answers = [
            open_stage(&rooted, "gone/sub/a.bin", false),
            open_stage(&rooted, "gone/sub/a.bin", true),
            open_stage(&rooted, "dir/gone/a.bin", false),
            open_stage(&rooted, "dir/gone/a.bin", true),
        ]
        .map(|answer| format!("{:?}", answer.map(drop)));

        let not_found = |folder: &str| format!("Err(NotFound(\"not found: {folder}\"))");
        assert_eq!(
            answers,
            [
                not_found("gone/sub"),
                not_found("gone/sub"),
                not_found("dir/gone"),
                not_found("dir/gone"),
            ]
        );
        assert_eq!(names_under(root.path()), before);
    }

    /// The folder an open stage holds is renamed away between the open and
    /// the feed, or between the feed and the commit: the commit answers the
    /// write conflict the staged write answers for a folder gone from its
    /// path, and nothing is published at the path, in the moved folder or
    /// anywhere else, as a replace and as a create.
    /// A folder with open handles inside cannot be renamed on Windows.
    #[cfg(unix)]
    #[test]
    fn an_open_stage_whose_folder_is_renamed_away_publishes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for create in [false, true] {
            for before_feed in [true, false] {
                let (root, rooted) = fixture();
                std::fs::create_dir(root.path().join("dir")).unwrap();
                let move_away =
                    || std::fs::rename(root.path().join("dir"), root.path().join("moved")).unwrap();
                let open = open_stage(&rooted, "dir/a.bin", create).unwrap();
                if before_feed {
                    move_away();
                }
                let staged = rooted.feed_stage(open, write_chunk("mine")).unwrap();
                if !before_feed {
                    move_away();
                }
                let publication = if create {
                    fs_ops::Publication::CreateNew
                } else {
                    fs_ops::Publication::Replace
                };

                let result = rooted.commit_staged(staged, publication);

                answers.push((
                    create,
                    before_feed,
                    format!("{:?}", result.map(drop)),
                    names_under(root.path()),
                ));
                expected.push((
                    create,
                    before_feed,
                    "Err(WriteConflict { current_mtime_ns: None })".to_string(),
                    strings(&["moved"]),
                ));
            }
        }
        assert_eq!(
            answers, expected,
            "(a create, moved before the feed, the answer, the tree)"
        );
    }

    /// The create stage finds a taken name when it opens, whatever holds
    /// it, and keeps that entry.
    #[test]
    fn the_create_stage_opened_in_an_existing_folder_refuses_a_taken_name() {
        for entry in Entry::all() {
            let (root, rooted) = fixture();
            let dir = root.path().join("dir");
            std::fs::create_dir(&dir).unwrap();
            entry.make(&dir.join("taken"));

            let opened = open_stage(&rooted, "dir/taken", true);

            assert_taken(&opened, "dir/taken");
            entry.assert_kept(&dir.join("taken"));
            assert_eq!(temporaries(&dir), Vec::<String>::new(), "{entry:?}");
        }
    }

    /// An open stage moves to the thread that feeds it; a folder token is
    /// the caller's to keep across threads.
    #[test]
    fn an_open_stage_is_send_and_a_folder_token_is_send_and_sync() {
        fn send<T: Send>() {}
        fn send_and_sync<T: Send + Sync>() {}
        send::<OpenStage>();
        send_and_sync::<OwnedFolder>();
        send_and_sync::<MadeFolder>();
    }

    /// A text create into an existing folder lands there, empty and with
    /// text, and leaves no temporary.
    #[test]
    fn a_text_create_in_an_existing_folder_lands_empty_and_with_text() {
        let (root, rooted) = fixture();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();

        rooted.create_text_in_existing("dir/empty.md", "").unwrap();
        rooted
            .create_text_in_existing("dir/full.md", "hello")
            .unwrap();
        rooted.create_text_in_existing("top.md", "top").unwrap();

        assert_eq!(
            names_under(root.path()),
            ["dir", "dir/empty.md", "dir/full.md", "top.md"]
        );
        assert_eq!(std::fs::read_to_string(dir.join("empty.md")).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(dir.join("full.md")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("top.md")).unwrap(),
            "top"
        );
    }

    /// A text create into a missing folder is not found, naming that
    /// folder, and makes nothing, empty or with text.
    #[test]
    fn a_text_create_in_a_missing_folder_answers_not_found_and_makes_nothing() {
        let (root, rooted) = fixture();
        let before = names_under(root.path());

        let answers = [
            rooted.create_text_in_existing("gone/sub/empty.md", ""),
            rooted.create_text_in_existing("gone/sub/full.md", "hello"),
        ]
        .map(|answer| format!("{answer:?}"));

        assert_eq!(answers, ["Err(NotFound(\"not found: gone/sub\"))"; 2]);
        assert_eq!(names_under(root.path()), before);
    }

    /// A text create into an existing folder refuses a name taken before
    /// it looks, and one taken at its publish step, empty or with text,
    /// and keeps the file that took it.
    #[test]
    fn a_text_create_in_an_existing_folder_refuses_a_taken_name() {
        let (root, rooted) = fixture();
        let dir = root.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("taken.md"), "theirs").unwrap();
        assert_taken(
            &rooted.create_text_in_existing("dir/taken.md", ""),
            "dir/taken.md",
        );
        assert_taken(
            &rooted.create_text_in_existing("dir/taken.md", "mine"),
            "dir/taken.md",
        );
        for (rel, content) in [("dir/late-empty.md", ""), ("dir/late.md", "mine")] {
            let target = root.path().join(rel);
            let (_guard, hook) = at_publish(&rooted, rel, {
                let target = target.clone();
                move || std::fs::write(target, "theirs").expect("write theirs")
            });

            let result = rooted.create_text_in_existing(rel, content);

            assert!(fired(&hook), "{rel}");
            assert_taken(&result, rel);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("taken.md")).unwrap(),
            "theirs"
        );
        assert_eq!(temporaries(&dir), Vec::<String>::new());
    }

    /// The mode of `path`'s file.
    #[cfg(unix)]
    fn mode(path: &Path) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        format!(
            "{:o}",
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        )
    }

    /// Give `path` the mode `mode`.
    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// How a stage is synced ahead and committed.
    #[cfg(unix)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum AheadForm {
        Create,
        Replace,
        Judged,
        /// Synced ahead as a judged replace, and committed as a judged
        /// text publication of "mine" in place of the staged body. Only
        /// the attribute tests, on Linux and macOS, make it.
        #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
        JudgedText,
    }

    /// The file syncs the durability seam met, and how many of them came
    /// before the publication call ([`file_syncs`]).
    #[cfg(unix)]
    type Syncs = (usize, Option<usize>);

    /// Stage "mine" at `rel` in `rooted`, judging the file there first for
    /// a judged form, sync it ahead in `form` under the durability seam,
    /// run `between`, and commit it in the same form: answer the size the
    /// commit published, or its error (for the judged text form, whether
    /// the name may hold the text, then the error), and the file syncs
    /// after the ahead sync and after the commit.
    #[cfg(unix)]
    fn synced_ahead_and_committed(
        rooted: &RootedFs,
        rel: &str,
        form: AheadForm,
        between: impl FnOnce(),
    ) -> (std::result::Result<u64, String>, Syncs, Syncs) {
        let judged = matches!(form, AheadForm::Judged | AheadForm::JudgedText);
        let judgment = judged.then(|| rooted.judge_file(rel).unwrap());
        let mut staged = rooted
            .stage_atomic_stream(rel, AtomicWriteKind::Bytes, write_chunk("mine"))
            .unwrap();
        let (guard, ops) = seam(false);
        match (form, &judgment) {
            (AheadForm::Create, _) => rooted.sync_staged(&mut staged, fs_ops::Ahead::Create),
            (AheadForm::Replace, _) => rooted.sync_staged(&mut staged, fs_ops::Ahead::Replace),
            (AheadForm::Judged | AheadForm::JudgedText, Some(judgment)) => {
                rooted.sync_staged(&mut staged, fs_ops::Ahead::Judged(judgment))
            }
            (AheadForm::Judged | AheadForm::JudgedText, None) => {
                unreachable!("a judged form is judged")
            }
        }
        .unwrap();
        let ahead = file_syncs(&ops.lock().unwrap());
        between();
        let failed = |error: ChanError| format!("{error:?}");
        let committed = match (form, judgment) {
            (AheadForm::Create, _) => rooted
                .commit_staged(staged, fs_ops::Publication::CreateNew)
                .map_err(failed),
            (AheadForm::Replace, _) => rooted
                .commit_staged(staged, fs_ops::Publication::Replace)
                .map_err(failed),
            (AheadForm::Judged, Some(judgment)) => rooted
                .commit_staged_judged(staged, judgment)
                .map_err(failed),
            (AheadForm::JudgedText, Some(judgment)) => rooted
                .publish_staged_text_judged(staged, judgment, "mine")
                .map_err(|failure| format!("{:?}, {:?}", failure.published, failure.error)),
            (AheadForm::Judged | AheadForm::JudgedText, None) => {
                unreachable!("a judged form is judged")
            }
        };
        drop(guard);
        let after = file_syncs(&ops.lock().unwrap());
        (committed.map(|stat| stat.size), ahead, after)
    }

    /// A stage synced ahead of its commit is synced once in all, by the
    /// ahead sync, before its publication, where nothing changed between:
    /// a create, a replace of the file at the name and a judged replace,
    /// the replaced file's mode carried over.
    #[cfg(unix)]
    #[test]
    fn a_stage_synced_ahead_is_synced_once_before_its_publication() {
        let mut answers = Vec::new();
        for form in [AheadForm::Create, AheadForm::Replace, AheadForm::Judged] {
            let (root, rooted) = fixture();
            let target = root.path().join("t.bin");
            if form != AheadForm::Create {
                std::fs::write(&target, "before").unwrap();
                set_mode(&target, 0o640);
            }
            let (committed, ahead, after) =
                synced_ahead_and_committed(&rooted, "t.bin", form, || {});
            answers.push((form, committed, ahead, after, mode(&target)));
        }
        let (control, control_fs) = fixture();
        control_fs
            .create_atomic_stream("c.bin", AtomicWriteKind::Bytes, write_chunk("x"))
            .unwrap();
        let created = mode(&control.path().join("c.bin"));
        assert_eq!(
            answers,
            [
                (AheadForm::Create, Ok(4), (1, None), (1, Some(1)), created),
                (
                    AheadForm::Replace,
                    Ok(4),
                    (1, None),
                    (1, Some(1)),
                    "640".to_string()
                ),
                (
                    AheadForm::Judged,
                    Ok(4),
                    (1, None),
                    (1, Some(1)),
                    "640".to_string()
                ),
            ],
            "(the form, the answer, the file syncs after the ahead sync and after the commit, \
             the mode published)"
        );
    }

    /// The replaced file's mode changed between the ahead sync and the
    /// commit, of a plain replace and of a judged one: the published file
    /// carries the changed mode, and the temporary is synced a second time,
    /// after the change and before the publication.
    #[cfg(unix)]
    #[test]
    fn a_mode_changed_after_the_ahead_sync_is_published_and_synced_again() {
        let mut answers = Vec::new();
        for form in [AheadForm::Replace, AheadForm::Judged] {
            let (root, rooted) = fixture();
            let target = root.path().join("t.bin");
            std::fs::write(&target, "before").unwrap();
            set_mode(&target, 0o640);
            let (committed, ahead, after) =
                synced_ahead_and_committed(&rooted, "t.bin", form, || set_mode(&target, 0o600));
            answers.push((form, committed, ahead, after, mode(&target)));
        }
        assert_eq!(
            answers,
            [
                (
                    AheadForm::Replace,
                    Ok(4),
                    (1, None),
                    (2, Some(2)),
                    "600".to_string()
                ),
                (
                    AheadForm::Judged,
                    Ok(4),
                    (1, None),
                    (2, Some(2)),
                    "600".to_string()
                ),
            ]
        );
    }

    /// A stage synced as a replace where no file had the name, so with
    /// nothing set on it, and committed as a plain replace once a file took
    /// the name, gives the published file that file's mode, after a second
    /// sync.
    #[cfg(unix)]
    #[test]
    fn a_file_put_at_the_name_after_an_ahead_sync_gives_its_mode_with_a_second_sync() {
        let (root, rooted) = fixture();
        let target = root.path().join("t.bin");

        let answer = synced_ahead_and_committed(&rooted, "t.bin", AheadForm::Replace, || {
            std::fs::write(&target, "theirs").unwrap();
            set_mode(&target, 0o604);
        });

        assert_eq!(answer, (Ok(4), (1, None), (2, Some(2))));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine");
        assert_eq!(mode(&target), "604");
    }

    /// A stage given a file's mode by its ahead sync publishes nothing
    /// where its commit captures none: a plain replace whose file was
    /// removed after the sync, and a judged one committed as a create
    /// (create-new or create-only) where the name is free. Each is the
    /// write conflict and leaves no temporary.
    #[cfg(unix)]
    #[test]
    fn a_stage_given_a_mode_ahead_publishes_nothing_where_its_commit_captures_none() {
        let mut answers = Vec::new();
        for commit in ["replace", "create-new", "create-only"] {
            let (root, rooted) = fixture();
            let target = root.path().join("t.bin");
            std::fs::write(&target, "before").unwrap();
            set_mode(&target, 0o640);
            let judgment = rooted.judge_file("t.bin").unwrap();
            let mut staged = rooted
                .stage_atomic_stream("t.bin", AtomicWriteKind::Bytes, write_chunk("mine"))
                .unwrap();
            let ahead = if commit == "replace" {
                fs_ops::Ahead::Replace
            } else {
                fs_ops::Ahead::Judged(&judgment)
            };
            rooted.sync_staged(&mut staged, ahead).unwrap();
            drop(judgment);
            std::fs::remove_file(&target).unwrap();

            let result = rooted.commit_staged(
                staged,
                match commit {
                    "replace" => fs_ops::Publication::Replace,
                    "create-new" => fs_ops::Publication::CreateNew,
                    _ => fs_ops::Publication::CreateOnly,
                },
            );

            answers.push((
                commit,
                format!("{:?}", result.map(drop)),
                names_under(root.path()),
            ));
        }
        let conflict = "Err(WriteConflict { current_mtime_ns: None })".to_string();
        assert_eq!(
            answers,
            [
                ("replace", conflict.clone(), Vec::new()),
                ("create-new", conflict.clone(), Vec::new()),
                ("create-only", conflict, Vec::new()),
            ]
        );
    }

    /// A stage whose ahead sync failed is spent, since a second `fsync`
    /// after a failed one can answer success without the data: the failed
    /// sync is the error; dropped, the stage leaves no temporary; a further
    /// ahead sync, a create commit and a judged commit of it each answer
    /// that an earlier sync failed, sync nothing, publish nothing and leave
    /// the name and the folder as they were.
    #[cfg(unix)]
    #[test]
    fn a_stage_whose_ahead_sync_failed_is_spent() {
        let (root, rooted) = fixture();
        let target = root.path().join("j.bin");
        std::fs::write(&target, "before").unwrap();
        let open = |rel| {
            let open = open_stage(&rooted, rel, true).unwrap();
            rooted.feed_stage(open, write_chunk("mine")).unwrap()
        };
        let mut dropped = open("dropped.bin");
        let mut created = open("created.bin");
        let judgment = rooted.judge_file("j.bin").unwrap();
        let mut replaced = rooted
            .stage_atomic_stream("j.bin", AtomicWriteKind::Bytes, write_chunk("mine"))
            .unwrap();
        let (guard, _failing) = seam(true);
        let failures = [
            rooted.sync_staged(&mut dropped, fs_ops::Ahead::Create),
            rooted.sync_staged(&mut created, fs_ops::Ahead::Create),
            rooted.sync_staged(&mut replaced, fs_ops::Ahead::Judged(&judgment)),
        ]
        .map(|failed| format!("{failed:?}"));
        drop(guard);
        drop(dropped);

        let (guard, ops) = seam(false);
        let again = rooted.sync_staged(&mut created, fs_ops::Ahead::Create);
        let after_again = file_syncs(&ops.lock().unwrap());
        let answers = [
            again,
            rooted
                .commit_staged(created, fs_ops::Publication::CreateNew)
                .map(drop),
            rooted.commit_staged_judged(replaced, judgment).map(drop),
        ]
        .map(|answer| format!("{answer:?}"));
        drop(guard);

        for failed in failures {
            assert!(
                failed.contains("injected temporary sync failure"),
                "{failed}"
            );
        }
        let spent =
            "Err(Io(\"fsync tmp: an earlier sync of the staged temporary failed\"))".to_string();
        assert_eq!(
            answers,
            [spent.clone(), spent.clone(), spent],
            "a further ahead sync, a create commit and a judged commit"
        );
        assert_eq!(
            after_again,
            (0, None),
            "the further ahead sync syncs nothing"
        );
        assert_eq!(
            file_syncs(&ops.lock().unwrap()),
            (0, None),
            "nothing is synced or published after the failed sync"
        );
        assert_eq!(names_under(root.path()), ["j.bin"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
    }

    /// A file `t.txt` under a fresh root, holding "before" and the
    /// attributes `user.chan.gone` = old, `user.chan.changed` = v1 and
    /// `user.chan.same` = s.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn attributed_target() -> (tempfile::TempDir, RootedFs, PathBuf) {
        let (root, rooted) = fixture();
        let target = root.path().join("t.txt");
        std::fs::write(&target, "before").unwrap();
        for (name, value) in [("gone", "old"), ("changed", "v1"), ("same", "s")] {
            xattr::set(&target, format!("user.chan.{name}"), value.as_bytes())
                .expect("the test filesystem takes user attributes");
        }
        (root, rooted, target)
    }

    /// Change the attributes of `target` as another program would: remove
    /// gone, set changed to v2 and add added = new.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn change_attributes(target: &Path) {
        xattr::remove(target, "user.chan.gone").expect("remove gone");
        xattr::set(target, "user.chan.changed", b"v2").expect("change changed");
        xattr::set(target, "user.chan.added", b"new").expect("add added");
    }

    /// The `user.chan.` attributes of `path` and their values, the names
    /// without that prefix, in name order.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn chan_attributes(path: &Path) -> Vec<(String, String)> {
        let mut attributes: Vec<(String, String)> = xattr::list(path)
            .expect("list attributes")
            .filter_map(|name| {
                let short = name.to_str()?.strip_prefix("user.chan.")?.to_string();
                let value = xattr::get(path, &name).expect("read an attribute")?;
                Some((short, String::from_utf8(value).expect("a UTF-8 value")))
            })
            .collect();
        attributes.sort();
        attributes
    }

    /// `pairs` as [`chan_attributes`] answers them.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn attributes(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// The forms of commit that take the replaced file's attributes over.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const REPLACING: [AheadForm; 3] =
        [AheadForm::Replace, AheadForm::Judged, AheadForm::JudgedText];

    /// The replaced file's attributes changed between the ahead sync and
    /// the commit, in each form that replaces it: one removed, one changed
    /// and one added. What takes the name carries the file's attributes as
    /// they are at the commit and none it lost since, and the temporary is
    /// synced a second time before the publication.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn attributes_changed_after_the_ahead_sync_are_published_as_they_are_at_the_commit() {
        let mut answers = Vec::new();
        for form in REPLACING {
            let (_root, rooted, target) = attributed_target();
            let (committed, _, after) =
                synced_ahead_and_committed(&rooted, "t.txt", form, || change_attributes(&target));
            answers.push((
                form,
                committed,
                after,
                std::fs::read_to_string(&target).unwrap(),
                chan_attributes(&target),
            ));
        }
        let published = attributes(&[("added", "new"), ("changed", "v2"), ("same", "s")]);
        assert_eq!(
            answers,
            REPLACING.map(|form| (
                form,
                Ok(4),
                (2, Some(2)),
                "mine".to_string(),
                published.clone()
            )),
            "(the form, the answer, the file syncs after the commit, the text and the \
             attributes published)"
        );
    }

    /// Nothing changed between the ahead sync and the commit: every
    /// attribute is kept, and a stream form syncs the temporary once in
    /// all, while the text form, whose text replaces the staged body,
    /// syncs it again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn attributes_unchanged_after_the_ahead_sync_are_all_kept() {
        let mut answers = Vec::new();
        for form in REPLACING {
            let (_root, rooted, target) = attributed_target();
            let (committed, _, after) = synced_ahead_and_committed(&rooted, "t.txt", form, || {});
            answers.push((form, committed, after, chan_attributes(&target)));
        }
        let kept = attributes(&[("changed", "v1"), ("gone", "old"), ("same", "s")]);
        assert_eq!(
            answers,
            [
                (AheadForm::Replace, Ok(4), (1, Some(1)), kept.clone()),
                (AheadForm::Judged, Ok(4), (1, Some(1)), kept.clone()),
                (AheadForm::JudgedText, Ok(4), (2, Some(2)), kept),
            ],
            "(the form, the answer, the file syncs after the commit, the attributes published)"
        );
    }

    /// The commit cannot show gone an attribute the file lost after the
    /// ahead sync, its removal from the temporary refused, in each form that
    /// replaces the file: it publishes nothing (for the text form, the name
    /// holds none of the text), syncs nothing more, answers the removal's
    /// error and removes the temporary, and the file keeps its text and its
    /// attributes as they were changed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attribute_the_commit_cannot_show_removed_publishes_nothing() {
        let mut answers = Vec::new();
        for form in REPLACING {
            let (root, rooted, target) = attributed_target();
            let (committed, _, after) = synced_ahead_and_committed(&rooted, "t.txt", form, || {
                change_attributes(&target);
                fs_ops::xattr_removal_refusal::set("user.chan.gone");
            });
            answers.push((
                form,
                committed,
                after,
                std::fs::read_to_string(&target).unwrap(),
                chan_attributes(&target),
                temporaries(root.path()),
            ));
        }
        let refused =
            "Io(\"remove tmp xattr user.chan.gone: Operation not permitted (os error 1)\")";
        let changed = attributes(&[("added", "new"), ("changed", "v2"), ("same", "s")]);
        assert_eq!(
            answers,
            REPLACING.map(|form| (
                form,
                Err(match form {
                    AheadForm::JudgedText => format!("No, {refused}"),
                    _ => refused.to_string(),
                }),
                (1, None),
                "before".to_string(),
                changed.clone(),
                Vec::<String>::new(),
            )),
            "(the form, the answer, the file syncs after the commit, the file's text and \
             attributes, the temporaries left)"
        );
    }

    /// A replace's commit removes an attribute the file lost after the
    /// ahead sync before it syncs the temporary again: read at that sync,
    /// the folder's temporary, the file being synced, carries none.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attribute_lost_after_the_ahead_sync_is_gone_from_the_temporary_at_its_sync() {
        use fs_ops::durability_hooks::{self, Op};

        let (root, rooted, target) = attributed_target();
        let committing = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _observer = durability_hooks::observe({
            let (on, folder) = (std::thread::current().id(), root.path().to_path_buf());
            let (committing, seen) = (Arc::clone(&committing), Arc::clone(&seen));
            move |op| {
                let Op::SyncFile(synced) = op else {
                    return Ok(());
                };
                if std::thread::current().id() != on || !committing.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let temporary = temporaries(&folder)
                    .into_iter()
                    .map(|name| folder.join(name))
                    .find(|path| durability_hooks::node(path).is_ok_and(|node| node == *synced));
                seen.lock().unwrap().push(temporary.map(|path| {
                    xattr::get(path, "user.chan.gone").map_err(|error| error.to_string())
                }));
                Ok(())
            }
        });

        let (committed, _, after) =
            synced_ahead_and_committed(&rooted, "t.txt", AheadForm::Replace, || {
                change_attributes(&target);
                committing.store(true, Ordering::SeqCst);
            });

        assert_eq!((committed, after), (Ok(4), (2, Some(2))));
        assert_eq!(
            *seen.lock().unwrap(),
            [Some(Ok(None))],
            "gone on the synced temporary at each file sync of the commit (None where the synced \
             file is no temporary of the folder)"
        );
    }

    /// An attribute the file lost between two ahead syncs is removed by the
    /// second, so a commit that finds nothing changed since publishes none
    /// of it, of a plain replace and of a judged one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attribute_lost_between_two_ahead_syncs_is_not_published() {
        let mut answers = Vec::new();
        for form in [AheadForm::Replace, AheadForm::Judged] {
            let (_root, rooted, target) = attributed_target();
            let judgment = (form == AheadForm::Judged).then(|| rooted.judge_file("t.txt").unwrap());
            let mut staged = rooted
                .stage_atomic_stream("t.txt", AtomicWriteKind::Bytes, write_chunk("mine"))
                .unwrap();
            let sync = |staged: &mut StagedWrite| match &judgment {
                Some(judgment) => rooted.sync_staged(staged, fs_ops::Ahead::Judged(judgment)),
                None => rooted.sync_staged(staged, fs_ops::Ahead::Replace),
            };
            sync(&mut staged).unwrap();
            xattr::remove(&target, "user.chan.gone").unwrap();
            sync(&mut staged).unwrap();

            let committed = match judgment {
                Some(judgment) => rooted.commit_staged_judged(staged, judgment),
                None => rooted.commit_staged(staged, fs_ops::Publication::Replace),
            };

            answers.push((
                form,
                committed
                    .map(|stat| stat.size)
                    .map_err(|e| format!("{e:?}")),
                std::fs::read_to_string(&target).unwrap(),
                chan_attributes(&target),
            ));
        }
        let published = attributes(&[("changed", "v1"), ("same", "s")]);
        assert_eq!(
            answers,
            [AheadForm::Replace, AheadForm::Judged].map(|form| (
                form,
                Ok(4),
                "mine".to_string(),
                published.clone()
            )),
            "(the form, the answer, the text and the attributes published)"
        );
    }

    /// An attribute the file lost after the ahead sync is gone from the
    /// temporary too by the commit, taken off it by another hand: the
    /// commit's removal meets the answer for a missing attribute, the read
    /// back shows it gone, and the commit publishes without it, in each
    /// form.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attribute_already_gone_from_the_temporary_is_shown_gone_and_published() {
        let mut answers = Vec::new();
        for form in REPLACING {
            let (root, rooted, target) = attributed_target();
            let (committed, _, _) = synced_ahead_and_committed(&rooted, "t.txt", form, || {
                xattr::remove(&target, "user.chan.gone").expect("remove gone from the file");
                let [temporary] = <[String; 1]>::try_from(temporaries(root.path()))
                    .expect("one temporary in the folder");
                xattr::remove(root.path().join(temporary), "user.chan.gone")
                    .expect("remove gone from the temporary");
            });
            answers.push((
                form,
                committed,
                std::fs::read_to_string(&target).unwrap(),
                chan_attributes(&target),
            ));
        }
        let published = attributes(&[("changed", "v1"), ("same", "s")]);
        assert_eq!(
            answers,
            REPLACING.map(|form| (form, Ok(4), "mine".to_string(), published.clone())),
            "(the form, the answer, the text and the attributes published)"
        );
    }

    /// Another writer renames `dir` under `root` to `moved`, and with
    /// `replace` makes a new `dir` at its path.
    #[cfg(unix)]
    fn move_folder_away(root: &Path, replace: bool) {
        std::fs::rename(root.join("dir"), root.join("moved")).expect("move dir aside");
        if replace {
            std::fs::create_dir(root.join("dir")).expect("make a new dir");
        }
    }

    /// The tree a create into `dir` leaves once `dir` was moved away, and
    /// with `replace` a new `dir` put at its path, where it made nothing.
    #[cfg(unix)]
    fn moved_away(replace: bool) -> Vec<String> {
        if replace {
            strings(&["dir", "moved"])
        } else {
            strings(&["moved"])
        }
    }

    /// The folder above the one an exclusive `mkdir` makes is renamed away
    /// at its publish step, and once more with a new folder put at its
    /// path: nothing is made in either folder, and the answer is the write
    /// conflict, as for a publication whose folder is no longer named.
    /// A folder with open handles inside cannot be renamed on Windows.
    #[cfg(unix)]
    #[test]
    fn an_exclusive_mkdir_whose_folder_above_moves_at_its_publish_step_makes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for replace in [false, true] {
            let (root, rooted) = fixture();
            std::fs::create_dir(root.path().join("dir")).unwrap();
            let (_guard, hook) = at_publish(&rooted, "dir/new", {
                let root = root.path().to_path_buf();
                move || move_folder_away(&root, replace)
            });

            let result = rooted.make_folder("dir/new");

            answers.push((
                replace,
                fired(&hook),
                format!("{:?}", result.map(drop)),
                names_under(root.path()),
            ));
            expected.push((
                replace,
                true,
                "Err(WriteConflict { current_mtime_ns: None })".to_string(),
                moved_away(replace),
            ));
        }
        assert_eq!(
            answers, expected,
            "(a new folder put at the path, the step ran, the answer, the tree)"
        );
    }

    /// The folder a text create into an existing folder opened is renamed
    /// away at its publish step, and once more with a new folder put at
    /// its path: empty or with text, nothing is made in either folder, and
    /// the answer is the write conflict.
    /// A folder with open handles inside cannot be renamed on Windows.
    #[cfg(unix)]
    #[test]
    fn a_text_create_in_an_existing_folder_that_moves_at_its_publish_step_makes_nothing() {
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for content in ["", "mine"] {
            for replace in [false, true] {
                let (root, rooted) = fixture();
                std::fs::create_dir(root.path().join("dir")).unwrap();
                let (_guard, hook) = at_publish(&rooted, "dir/new.md", {
                    let root = root.path().to_path_buf();
                    move || move_folder_away(&root, replace)
                });

                let result = rooted.create_text_in_existing("dir/new.md", content);

                answers.push((
                    content,
                    replace,
                    fired(&hook),
                    format!("{result:?}"),
                    names_under(root.path()),
                ));
                expected.push((
                    content,
                    replace,
                    true,
                    "Err(WriteConflict { current_mtime_ns: None })".to_string(),
                    moved_away(replace),
                ));
            }
        }
        assert_eq!(
            answers, expected,
            "(the content, a new folder put at the path, the step ran, the answer, the tree)"
        );
    }
}

#[cfg(all(test, unix))]
mod sync_as_read_tests {
    use super::*;
    use crate::fs_ops::durability_hooks::{self, Node, ObserverGuard, Op};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn node(path: &Path) -> Node {
        durability_hooks::node(path).expect("node")
    }

    fn present(look: Look) -> LookedFile {
        match look {
            Look::Present(looked) => looked,
            other => panic!("not present: {other:?}"),
        }
    }

    /// A root holding `real/sub/doc.md` and a link `link -> real/sub`, with
    /// its file system.
    fn linked_tree() -> (tempfile::TempDir, RootedFs) {
        let root = tempfile::tempdir().expect("tempdir");
        let sub = root.path().join("real/sub");
        std::fs::create_dir_all(&sub).expect("make real/sub");
        std::fs::write(sub.join("doc.md"), "mine").expect("write doc.md");
        std::os::unix::fs::symlink("real/sub", root.path().join("link")).expect("make link");
        let fs = RootedFs::open(root.path().to_path_buf(), 1 << 20).expect("open rooted fs");
        (root, fs)
    }

    /// Move `root/real` aside, make a new `root/real` and move the same
    /// `sub` into it: the link, `sub` and the file in it are unchanged.
    fn rebuild_real_around_sub(root: &Path) {
        let (real, aside) = (root.join("real"), root.join("real-aside"));
        std::fs::rename(&real, &aside).expect("move real aside");
        std::fs::create_dir(&real).expect("make a new real");
        std::fs::rename(aside.join("sub"), real.join("sub")).expect("move sub into the new real");
    }

    /// Run `then` once, on this thread, where the sync of the directory `at`
    /// is met, just before that sync; the flag says whether it ran.
    fn at_sync_of(
        at: Node,
        then: impl Fn() + Send + Sync + 'static,
    ) -> (ObserverGuard, Arc<AtomicBool>) {
        let on = std::thread::current().id();
        let fired = Arc::new(AtomicBool::new(false));
        let guard = durability_hooks::observe({
            let fired = Arc::clone(&fired);
            move |op| {
                if std::thread::current().id() == on
                    && *op == Op::SyncDir(at)
                    && !fired.swap(true, Ordering::SeqCst)
                {
                    then();
                }
                Ok(())
            }
        });
        (guard, fired)
    }

    /// A file looked at through a link to `real/sub`: when `real` is moved
    /// aside while it is synced and a new `real` holding the same `sub` is
    /// made, the sync of what was read fails, since the new `real`, whose
    /// entry now leads to the file, was never synced; with nothing moved the
    /// same sync succeeds.
    #[test]
    fn syncing_what_was_read_through_a_link_fails_once_a_real_parent_is_replaced_while_it_is_synced(
    ) {
        for replaced in [false, true] {
            let (root, fs) = linked_tree();
            let looked = present(fs.look("link/doc.md"));
            let held: PathBuf = root.path().to_path_buf();
            let (guard, fired) = at_sync_of(node(&root.path().join("real")), move || {
                if replaced {
                    rebuild_real_around_sub(&held);
                }
            });

            let synced = looked.sync_as_read();

            drop(guard);
            assert!(
                fired.load(Ordering::SeqCst),
                "replaced {replaced}: the sync of real was met"
            );
            if replaced {
                assert!(
                    matches!(&synced, Err(error) if error.to_string().contains("changed while they were synced")),
                    "replaced: the sync fails: {synced:?}"
                );
            } else {
                assert!(
                    synced.is_ok(),
                    "not replaced: the sync succeeds: {synced:?}"
                );
            }
        }
    }

    /// A reported write through a link to `real/sub`: when `real` is moved
    /// aside while the climb above the published file syncs it and a new
    /// `real` holding the same `sub` is made, the write is not known to be
    /// published, since the new `real`, whose entry now leads to the file,
    /// was never synced, and the name holds the new text; with nothing moved
    /// the same write succeeds.
    #[test]
    fn a_reported_write_through_a_link_is_unknown_once_a_real_parent_is_replaced_while_it_is_synced(
    ) {
        for replaced in [false, true] {
            let (root, fs) = linked_tree();
            let token = fs.stat("link/doc.md").expect("stat").mtime_ns;
            let held: PathBuf = root.path().to_path_buf();
            let (guard, fired) = at_sync_of(node(&root.path().join("real")), move || {
                if replaced {
                    rebuild_real_around_sub(&held);
                }
            });

            let written = fs.write_text_if_unchanged_reported("link/doc.md", token, None, "theirs");

            drop(guard);
            assert!(
                fired.load(Ordering::SeqCst),
                "replaced {replaced}: the sync of real was met"
            );
            if replaced {
                assert!(
                    matches!(&written, Err(failure) if failure.published == fs_ops::Published::Unknown
                        && failure.error.to_string().contains("changed while they were synced")),
                    "replaced: the write is not known to be published: {written:?}"
                );
            } else {
                assert!(
                    written.is_ok(),
                    "not replaced: the write succeeds: {written:?}"
                );
            }
            assert_eq!(
                std::fs::read_to_string(root.path().join("real/sub/doc.md")).expect("read"),
                "theirs",
                "replaced {replaced}: the name holds the new text"
            );
        }
    }

    /// A file looked at by its direct path `real/sub/doc.md`: `real` moved
    /// aside while it is synced and a new `real` holding the same `sub`
    /// made, the sync of what was read fails.
    #[test]
    fn syncing_what_was_read_by_its_direct_path_fails_once_its_parent_is_replaced_while_it_is_synced(
    ) {
        let (root, fs) = linked_tree();
        let looked = present(fs.look("real/sub/doc.md"));
        let held: PathBuf = root.path().to_path_buf();
        let (guard, fired) = at_sync_of(node(&root.path().join("real")), move || {
            rebuild_real_around_sub(&held)
        });

        let synced = looked.sync_as_read();

        drop(guard);
        assert!(fired.load(Ordering::SeqCst), "the sync of real was met");
        assert!(synced.is_err(), "the sync fails: {synced:?}");
    }
}

#[cfg(test)]
mod change_time_query_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A root holding `a.md`, with its file system and the path the hooks
    /// of a look and of a chunked read are keyed by.
    fn rooted() -> (tempfile::TempDir, RootedFs, std::path::PathBuf) {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join("a.md"), "before").expect("write a.md");
        let fs = RootedFs::open(root.path().to_path_buf(), 1 << 20).expect("open rooted fs");
        let path = root.path().join("a.md");
        (root, fs, path)
    }

    /// A hook that counts its runs in `ran` and answers `answer`.
    fn counted(
        ran: &Arc<AtomicUsize>,
        answer: fn() -> std::io::Result<()>,
    ) -> impl FnOnce() -> std::io::Result<()> + Send + 'static {
        let ran = Arc::clone(ran);
        move || {
            ran.fetch_add(1, Ordering::SeqCst);
            answer()
        }
    }

    fn injected() -> std::io::Result<()> {
        Err(std::io::Error::other("injected change time failure"))
    }

    /// A change time query of a look that fails, after the first stat, after
    /// the second, or after both, is that stat failing: the look cannot be
    /// read and nothing it read is trusted, never two equal samples.
    #[test]
    fn a_look_whose_change_time_query_fails_cannot_be_read() {
        for (case, first, second) in [
            ("both", true, true),
            ("the first", true, false),
            ("the second", false, true),
        ] {
            let (_root, fs, path) = rooted();
            let ran = Arc::new(AtomicUsize::new(0));
            let _first =
                first.then(|| look_hooks::before_first_change_time(&path, counted(&ran, injected)));
            let _second = second
                .then(|| look_hooks::before_second_change_time(&path, counted(&ran, injected)));

            let look = fs.look("a.md");

            assert!(
                matches!(&look, Look::CannotBeRead { error, .. } if error.to_string().contains("injected change time failure")),
                "{case}: the look cannot be read: {look:?}"
            );
            assert_eq!(ran.load(Ordering::SeqCst), 1, "{case}: one query failed");
        }
    }

    /// Both change time queries of a look succeed and the file is rewritten
    /// between them at its length, its modification time put back: the
    /// sample changed, and the look is no look. The rewrite waits for the
    /// file system's clock to pass the file's times, so it moves the change
    /// time however coarse that clock.
    #[test]
    fn a_look_whose_change_time_moved_between_queries_that_succeed_is_no_look() {
        let (_root, fs, path) = rooted();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let rewrote = Arc::new(AtomicUsize::new(0));
        let _first = look_hooks::before_first_change_time(&path, counted(&ran, || Ok(())));
        let _second = look_hooks::before_second_change_time(&path, counted(&ran, || Ok(())));
        let _rewrite = look_hooks::before_second_stat(&path, {
            let (path, rewrote) = (path.clone(), Arc::clone(&rewrote));
            move || {
                use std::io::Write as _;
                crate::workspace::wait_until_writes_are_stamped_after(&path);
                let mut same_length = std::fs::OpenOptions::new().write(true).open(&path)?;
                same_length.write_all(b"BEFORE")?;
                same_length.set_modified(modified)?;
                rewrote.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });

        let look = fs.look("a.md");

        assert_eq!(rewrote.load(Ordering::SeqCst), 1, "the rewrite ran");
        assert_eq!(ran.load(Ordering::SeqCst), 2, "both queries ran");
        let now = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (now.len(), now.modified().unwrap()),
            (6, modified),
            "the length and the modification time are put back"
        );
        assert!(
            matches!(&look, Look::NoLook(error) if error.to_string().contains("changed while it was looked at")),
            "{look:?}"
        );
    }

    /// What a chunked read of `a.md` answered, with every event it streamed:
    /// `Meta`, the text of each chunk, and `Done`.
    fn read_chunked(fs: &RootedFs, mut at_meta: impl FnMut()) -> (Result<()>, Vec<String>) {
        let mut events = Vec::new();
        let read = fs.read_text_with_stat_chunked("a.md", 2, |event| {
            events.push(match event {
                TextReadEvent::Meta(_) => {
                    at_meta();
                    "Meta".to_string()
                }
                TextReadEvent::Chunk(chunk) => chunk.to_string(),
                TextReadEvent::Done => "Done".to_string(),
            });
            true
        });
        (read, events)
    }

    /// A change time query of a chunked read that fails, after its first
    /// stat, after its second, or after both, is that stat failing: the read
    /// fails, and it never reaches `Done`.
    #[test]
    fn a_chunked_read_whose_change_time_query_fails_fails() {
        for (case, first, second) in [
            ("both", true, true),
            ("the first", true, false),
            ("the second", false, true),
        ] {
            let (_root, fs, path) = rooted();
            let ran = Arc::new(AtomicUsize::new(0));
            let _first = first.then(|| {
                look_hooks::before_chunked_read_first_change_time(&path, counted(&ran, injected))
            });
            let _second = second.then(|| {
                look_hooks::before_chunked_read_second_change_time(&path, counted(&ran, injected))
            });

            let (read, events) = read_chunked(&fs, || {});

            assert!(
                matches!(&read, Err(error) if error.to_string().contains("injected change time failure")),
                "{case}: the read fails: {read:?} after {events:?}"
            );
            assert!(
                !events.iter().any(|event| event == "Done"),
                "{case}: {events:?}"
            );
            assert_eq!(ran.load(Ordering::SeqCst), 1, "{case}: one query failed");
        }
    }

    /// Both change time queries of a chunked read succeed and the file is
    /// rewritten between them at its length, its modification time put
    /// back: the sample changed, and the read fails as one the file was
    /// written during. The rewrite waits for the file system's clock to pass
    /// the file's times, so it moves the change time however coarse that
    /// clock.
    #[test]
    fn a_chunked_read_whose_change_time_moved_between_queries_that_succeed_fails() {
        let (_root, fs, path) = rooted();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let _first =
            look_hooks::before_chunked_read_first_change_time(&path, counted(&ran, || Ok(())));
        let _second =
            look_hooks::before_chunked_read_second_change_time(&path, counted(&ran, || Ok(())));

        let mut rewrote = 0;
        let (read, events) = read_chunked(&fs, || {
            use std::io::Write as _;
            crate::workspace::wait_until_writes_are_stamped_after(&path);
            let mut same_length = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            same_length.write_all(b"BEFORE").unwrap();
            same_length.set_modified(modified).unwrap();
            rewrote += 1;
        });

        assert_eq!(rewrote, 1, "the rewrite ran");
        assert_eq!(ran.load(Ordering::SeqCst), 2, "both queries ran");
        let now = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (now.len(), now.modified().unwrap()),
            (6, modified),
            "the length and the modification time are put back"
        );
        assert!(
            matches!(&read, Err(error) if error.to_string().contains("was written while it was read")),
            "{read:?} after {events:?}"
        );
    }
}

//! A capability-rooted store for chan's own records about one workspace.
//!
//! A workspace's sidecar directory in the chan home holds the state chan
//! manages for it. A layer above that keeps records there, as chan-server
//! does for the editor's recovery, writes and reads them through a
//! `SidecarStore`: the crate-private `RootedFs` core a `Workspace` delegates
//! to, opened at one directory of the sidecar. A record gets the same
//! chunk-fed atomic writer and bounded reader as a file of the workspace,
//! and its path cannot leave the store's directory, without the record
//! passing through the facade that serves the user's own tree.
//!
//! The store also lists its records and removes them, so a layer that keeps
//! one record per unsaved state can drop a record once the state is saved
//! and find, at the next open, every record a previous process left. A
//! listing says which parts of the store it could not read, so that layer
//! can tell a store it saw whole from one that may hold records it did not
//! see.
//!
//! A layer that must tell another party what reached the disk creates,
//! appends to and removes a file through the store's durable operations,
//! each of which answers an [`Outcome`], and reads one back with
//! [`SidecarStore::read_strict`]. Each reaches its file's directory by a walk
//! from the store's root that follows no link, one directory at a time, and
//! a creation makes the directories it needs one at a time, syncing each in
//! its parent.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use cap_std::fs::Dir;

use crate::error::{ChanError, Result};
use crate::file_identity;
use crate::fs_ops::{self, AtomicWriteKind, AtomicWriteSink};
use crate::rooted_fs::{describe_cap_file_kind, ListPolicy, RootedFs};
use crate::workspace::{BoundedFileReader, FileStat, WorkspacePath};

// Name a stage of an operation on the store at `$root` to the test observers
// (`stages`), whose error is that stage's failure. A build without test hooks
// names it to nobody and answers success.
#[cfg(any(test, feature = "test-hooks"))]
macro_rules! reach {
    ($root:expr, $rel:expr, $stage:ident) => {
        stages::reach($root, $rel, stages::Stage::$stage)
    };
}

#[cfg(not(any(test, feature = "test-hooks")))]
macro_rules! reach {
    ($root:expr, $rel:expr, $stage:ident) => {{
        let _ = &$rel;
        ::std::io::Result::<()>::Ok(())
    }};
}

/// What a durable operation of a [`SidecarStore`] is known to have done. A
/// layer that tells another party what reached the disk answers from this
/// alone.
#[must_use = "an outcome says whether the operation reached the store"]
#[derive(Debug)]
pub enum Outcome<T> {
    /// Every stage of the operation returned success in this one attempt.
    Done(T),
    /// It is known that nothing of the operation reached the store.
    NotDone(ChanError),
    /// Anything else: some or all of the operation may have reached the
    /// store.
    Unknown(ChanError),
}

impl<T> Outcome<T> {
    /// `Done` as `Ok`, and the error of either other outcome as `Err`.
    pub fn into_result(self) -> Result<T> {
        match self {
            Self::Done(value) => Ok(value),
            Self::NotDone(error) | Self::Unknown(error) => Err(error),
        }
    }
}

/// The directory of a workspace's editor recovery store
/// ([`WorkspacePaths::editor_sessions`](crate::paths::WorkspacePaths::editor_sessions))
/// that holds the records in use, one per document or drawing with unsaved
/// text.
pub const RECOVERY_RECORDS: &str = "v1";

/// The directory of a workspace's editor recovery store that holds the
/// records the editor could not use, set aside until the person removes
/// them.
pub const RECOVERY_SET_ASIDE: &str = "unusable";

/// Refuse a wipe of the editor recovery store at `dir` while it holds any
/// record, in use or set aside, or any part of it cannot be read, and, with
/// `drafts`, while that drafts directory holds a draft that holds text or
/// cannot be read ([`drafts_holding_text`]):
/// [`ChanError::UnsavedRecoveryText`], naming what was found, the records
/// relative to `dir` and the drafts by name. A record and a draft hold text
/// that may be in no file. A record is judged by where it is, never by what
/// it holds, so whatever the editor can or cannot read of one keeps it; a
/// draft by whether any file in it has a byte. A store or a drafts directory
/// that does not exist holds nothing.
pub fn refuse_over_unsaved_text(dir: &Path, drafts: Option<&Path>) -> Result<()> {
    let mut records = Vec::new();
    let mut unreadable = Vec::new();
    match SidecarStore::open_existing(dir.to_path_buf()) {
        Ok(None) => {}
        Ok(Some(store)) => {
            for held in [RECOVERY_RECORDS, RECOVERY_SET_ASIDE] {
                match store.list(held) {
                    Ok(listing) => {
                        records.extend(listing.records);
                        unreadable.extend(listing.unreadable);
                    }
                    Err(error) => {
                        tracing::warn!(dir = %dir.display(), held, %error, "a recovery store directory cannot be listed");
                        unreadable.push(format!("{held}/"));
                    }
                }
            }
        }
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "a recovery store cannot be opened");
            unreadable.push("./".to_string());
        }
    }
    let held_drafts = drafts.map(drafts_holding_text).unwrap_or_default();
    if records.is_empty() && unreadable.is_empty() && held_drafts.is_empty() {
        return Ok(());
    }
    records.sort();
    unreadable.sort();
    Err(ChanError::UnsavedRecoveryText {
        store: dir.to_path_buf(),
        records,
        unreadable,
        drafts: held_drafts,
    })
}

/// The drafts in the drafts directory `dir` that hold text, by name, sorted:
/// every directory in it holding, at any depth, a file with a byte in it
/// other than the draft's own lifetime marker, and every draft or entry
/// whose type or listing cannot be read, which may hold text. A directory
/// with no file, or with only the marker and empty files, holds nothing the
/// person typed or added, and a wipe of it loses nothing. The drafts
/// directory itself, when it cannot be listed or its listing skipped an
/// entry, is named `./`. A file beside the drafts is no draft, and neither
/// is a symlink, which no draft is; a symlink inside a draft holds no bytes
/// of its own, and is not followed.
pub fn drafts_holding_text(dir: &Path) -> Vec<String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "a drafts directory cannot be listed");
            return vec!["./".to_string()];
        }
    };
    let mut drafts = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(dir = %dir.display(), %error, "a drafts directory entry cannot be read");
                drafts.push("./".to_string());
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                if holds_text(&entry.path(), true) {
                    drafts.push(name);
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(draft = name, %error, "a drafts directory entry cannot be looked at");
                drafts.push(name);
            }
        }
    }
    drafts.sort();
    drafts.dedup();
    drafts
}

/// Whether the draft directory `dir`, or a directory inside one, holds a
/// file with a byte in it, the lifetime marker at a draft's top (`top`)
/// aside, or anything that cannot be read, which may.
fn holds_text(dir: &Path, top: bool) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        tracing::warn!(dir = %dir.display(), "a draft cannot be listed");
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        if top && entry.file_name() == crate::drafts::WORKSPACE_ID_FILE {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            return true;
        };
        let held = if kind.is_dir() {
            holds_text(&entry.path(), false)
        } else if kind.is_file() {
            entry.metadata().map_or(true, |meta| meta.len() > 0)
        } else {
            false
        };
        if held {
            return true;
        }
    }
    false
}

/// Records under one directory of a workspace's sidecar. Paths are relative
/// to that directory.
pub struct SidecarStore {
    fs: RootedFs,
    /// The directories of the store, by store-relative path, that this store
    /// has anchored: it synced the directory's parent with success after it
    /// found or made the directory there, and that parent is anchored or is
    /// the store's root, so the directory's entry survives a crash (on Unix;
    /// off Unix a directory sync is no call and nothing is claimed).
    ///
    /// The memory is sound for the store alone, which is its only writer: the
    /// store removes files and never a directory, and its tree is removed
    /// only as a whole, under the workspace lock, so a directory it anchored
    /// keeps its entry for as long as the store lives. A directory the walk
    /// makes again after something else removed it is synced in its parent
    /// whatever this set says.
    anchored: Mutex<HashSet<String>>,
}

/// What one component of a walk found at its name, looked at without
/// following it.
enum Step {
    /// No entry has the name.
    Absent,
    /// An entry that is not a directory, a symbolic link included, of the
    /// kind named: refused, never followed.
    NotDir(&'static str),
    /// The directory, opened without following a link and checked to be the
    /// directory the look saw.
    Dir(Dir),
}

/// How far a walk that only reads found the directories on the way to a
/// file.
enum Reach {
    /// Every directory opened: the file's own, by its store-relative path.
    Whole { dir: Arc<Dir>, rel: String },
    /// A directory on the way is absent: the deepest one that opened, by its
    /// store-relative path, empty for the store's root.
    Short { dir: Arc<Dir>, rel: String },
}

/// Look at the one name `name` in `parent` without following it, and open
/// the directory it holds, refusing anything else.
fn step(parent: &Dir, name: &OsStr) -> io::Result<Step> {
    let node = match file_identity::dir_at(parent, name) {
        Ok(Some(node)) => node,
        Ok(None) => return Ok(Step::NotDir(kind_at(parent, name))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Step::Absent),
        Err(error) => return Err(error),
    };
    file_identity::open_dir_at(parent, name, node)?
        .map(Step::Dir)
        .ok_or_else(|| io::Error::other("the directory changed while it was opened"))
}

/// The kind of the entry `name` holds in `parent`, for a refusal.
fn kind_at(parent: &Dir, name: &OsStr) -> &'static str {
    parent
        .symlink_metadata(name)
        .map_or("unknown", |meta| describe_cap_file_kind(&meta.file_type()))
}

/// The store-relative path of `name` in the directory at `dir`.
fn child_rel(dir: &str, name: &OsStr) -> String {
    let name = name.to_string_lossy();
    if dir.is_empty() {
        name.into_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The directories on the way to the file a validated store path names, and
/// its leaf.
fn split_leaf(path: &Path) -> Result<(Vec<&OsStr>, &OsStr)> {
    let mut names: Vec<&OsStr> = path.iter().collect();
    let leaf = names.pop().ok_or(ChanError::PathEmpty)?;
    Ok((names, leaf))
}

/// The refusal of a walk at the store-relative path `rel`, which holds an
/// entry of `kind` where a directory should be.
fn not_a_directory(kind: &str, rel: &str) -> ChanError {
    ChanError::SpecialFile {
        kind: kind.to_string(),
        path: PathBuf::from(rel),
    }
}

/// What a strict read of one file of the store found
/// ([`SidecarStore::read_strict`]). A failure to find out is the read's
/// error, never one of these.
#[derive(Debug, PartialEq, Eq)]
pub enum StrictRead {
    /// Nothing is at the name: a directory on the way is absent, or the name
    /// is, under a directory that was opened.
    Absent,
    /// The name holds something other than a regular file, of the kind named
    /// (`directory`, `symlink`, `fifo`, ...): it was not followed, moved or
    /// removed.
    NotRegular(&'static str),
    /// Every byte of the file, read through one handle, while the name held
    /// the file that handle opened.
    Bytes(Vec<u8>),
    /// The file holds more than the bound: `size` bytes, or more.
    OverBound { size: u64 },
}

/// Open `leaf` in `parent` to read it, without following a final symbolic
/// link and without blocking on a special file (`O_NOFOLLOW | O_NONBLOCK`),
/// so a FIFO put at the name after it was looked at cannot hold the caller.
/// `Ok(None)` is a symbolic link at the name.
#[cfg(unix)]
fn open_to_read(parent: &Dir, leaf: &OsStr) -> io::Result<Option<cap_std::fs::File>> {
    use rustix::fs::{openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match openat(parent, leaf, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(cap_std::fs::File::from_std(std::fs::File::from(fd)))),
        Err(errno) if file_identity::names_a_symlink(errno) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

/// Create `leaf` in `parent` for writing, exclusively and without following
/// a link (`O_CREAT | O_EXCL | O_NOFOLLOW`): any entry at the name, a link
/// included, fails the create, so it never truncates or writes through a
/// file another name holds.
#[cfg(unix)]
fn create_new(parent: &Dir, leaf: &OsStr) -> io::Result<std::fs::File> {
    use rustix::fs::{openat, Mode, OFlags};
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(parent, leaf, flags, Mode::from_raw_mode(0o666))?;
    Ok(std::fs::File::from(fd))
}

/// Create `leaf` in `parent` for writing, exclusively (`CREATE_NEW` on
/// Windows): any entry at the name, a reparse point included, fails the
/// create.
#[cfg(not(unix))]
fn create_new(parent: &Dir, leaf: &OsStr) -> io::Result<std::fs::File> {
    parent
        .open_with(
            leaf,
            cap_std::fs::OpenOptions::new().write(true).create_new(true),
        )
        .map(cap_std::fs::File::into_std)
}

/// A file of the store that [`SidecarStore::create_exclusive`] made, open
/// for appends through this handle, the one that created it, and through
/// nothing else. Dropping it closes the file.
///
/// An append whose outcome is [`Outcome::Unknown`] closes the file, and the
/// handle writes and syncs nothing after it: after a failed `fsync` the
/// kernel may report the next one clean without the data, so no later sync
/// through it could be trusted.
#[derive(Debug)]
pub struct AppendHandle {
    /// `None` once an append's outcome is unknown.
    file: Option<std::fs::File>,
    written: u64,
    rel: String,
    #[cfg(any(test, feature = "test-hooks"))]
    root: PathBuf,
}

impl AppendHandle {
    /// Write `bytes` at the end of the file, then sync it (`sync_all`).
    ///
    /// `Done`: the write and the sync returned success. `NotDone`: no write
    /// was issued, as for every append after an unknown one. `Unknown`: a
    /// write was issued and it, or the sync, failed; the file is closed.
    pub fn append(&mut self, bytes: &[u8]) -> Outcome<()> {
        let Some(file) = self.file.as_mut() else {
            return Outcome::NotDone(ChanError::Io(format!(
                "sidecar record {} is closed after an append whose outcome is unknown",
                self.rel
            )));
        };
        if let Err(error) = reach!(&self.root, &self.rel, AppendWrite) {
            return Outcome::NotDone(ChanError::io_with_context(
                error,
                format!("appending to sidecar record {}", self.rel),
            ));
        }
        if let Err(error) = io::Write::write_all(file, bytes) {
            return self.unknown(error, "appending to");
        }
        self.written = self
            .written
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if let Err(error) = reach!(&self.root, &self.rel, AppendSync).and_then(|()| file.sync_all())
        {
            return self.unknown(error, "syncing");
        }
        Outcome::Done(())
    }

    /// How many bytes the handle has written to its file in all, the
    /// creation's first bytes included: the sum of the writes that returned
    /// success.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Close the file after a failed write or sync, and answer `Unknown`.
    fn unknown(&mut self, error: io::Error, doing: &str) -> Outcome<()> {
        self.file = None;
        Outcome::Unknown(ChanError::io_with_context(
            error,
            format!("{doing} sidecar record {}", self.rel),
        ))
    }

    /// The handle's descriptor, for a test that fails its next write.
    #[cfg(all(test, unix))]
    fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        self.file.as_ref().map(AsRawFd::as_raw_fd)
    }
}

/// Open `leaf` in `parent` to read it. Windows opens a reparse point itself
/// (`FILE_FLAG_OPEN_REPARSE_POINT`), never its target, and the caller's check
/// of the handle refuses it; there is nothing there that blocks an open.
#[cfg(not(unix))]
fn open_to_read(parent: &Dir, leaf: &OsStr) -> io::Result<Option<cap_std::fs::File>> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    parent.open_with(leaf, &options).map(Some)
}

/// What a listing of a directory of the store found.
#[derive(Debug, Default)]
pub struct SidecarListing {
    /// Every record found, as a store-relative path, in no set order.
    pub records: Vec<String>,
    /// What the listing could not read, as store-relative paths, in no set
    /// order: every directory, the listed one included, that could not be
    /// listed or had an entry that could not be read, named with a trailing
    /// `/`, and every entry that could not be looked at, named as it is.
    /// Records under them, or that they are, may be missing from `records`.
    pub unreadable: Vec<String>,
}

impl SidecarStore {
    /// Open the store at `dir`, creating the directory when it is absent.
    pub(crate) fn open(dir: PathBuf, transfer_max_bytes: u64) -> Result<Self> {
        std::fs::create_dir_all(&dir).map_err(|error| {
            ChanError::io_with_context(error, format!("creating {}", dir.display()))
        })?;
        Ok(Self {
            fs: RootedFs::open(dir, transfer_max_bytes)?,
            anchored: Mutex::default(),
        })
    }

    /// Open the store at `dir` to read what it holds, creating nothing:
    /// `None` when there is no directory there, so a store that was never
    /// written holds nothing. Its writer takes no bytes past the reader's
    /// own bounds.
    pub fn open_existing(dir: PathBuf) -> Result<Option<Self>> {
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(ChanError::io_with_context(
                    error,
                    format!("looking at {}", dir.display()),
                ))
            }
        }
        Ok(Some(Self {
            fs: RootedFs::open(dir, 0)?,
            anchored: Mutex::default(),
        }))
    }

    /// The directory the store is opened at, as it was given.
    pub fn root(&self) -> &std::path::Path {
        self.fs.root()
    }

    /// Walk from the store's root to the directory the store-relative
    /// `dirs` name, one component at a time, each looked at and opened
    /// without following a link; a symbolic link, or anything else that is
    /// not a directory, at a component is refused. The walk stops at the
    /// first absent component and answers how far the path exists.
    fn walk_existing(&self, dirs: &[&OsStr]) -> Result<Reach> {
        let mut parent = self.fs.dir();
        let mut at = String::new();
        for name in dirs {
            let rel = child_rel(&at, name);
            let found = step(&parent, name).map_err(|error| {
                ChanError::io_with_context(error, format!("opening the store directory {rel}"))
            })?;
            match found {
                Step::Dir(dir) => parent = Arc::new(dir),
                Step::Absent => {
                    return Ok(Reach::Short {
                        dir: parent,
                        rel: at,
                    })
                }
                Step::NotDir(kind) => return Err(not_a_directory(kind, &rel)),
            }
            at = rel;
        }
        Ok(Reach::Whole {
            dir: parent,
            rel: at,
        })
    }

    /// Walk from the store's root to the directory the store-relative
    /// `dirs` name as [`walk_existing`](Self::walk_existing) does, making
    /// each absent component alone, one `mkdir` in its parent's handle, and
    /// anchoring every component: each is synced in its parent unless it was
    /// found and is anchored already, and one the walk made is synced
    /// whatever the anchored set says. A component enters the set only after
    /// its parent's sync returned success. Answers the directory and its
    /// store-relative path; an error leaves nothing at a file's name.
    fn walk_making(&self, dirs: &[&OsStr]) -> Result<(Arc<Dir>, String)> {
        let mut parent = self.fs.dir();
        let mut at = String::new();
        for name in dirs {
            let rel = child_rel(&at, name);
            let open = |parent: &Dir| {
                step(parent, name).map_err(|error| {
                    ChanError::io_with_context(error, format!("opening the store directory {rel}"))
                })
            };
            let mut found = open(&parent)?;
            let mut made = false;
            if matches!(found, Step::Absent) {
                match reach!(self.root(), &rel, WalkMkdir).and_then(|()| parent.create_dir(name)) {
                    Ok(()) => made = true,
                    // Made by another walk meanwhile: found, then.
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        return Err(ChanError::io_with_context(
                            error,
                            format!("making the store directory {rel}"),
                        ))
                    }
                }
                found = open(&parent)?;
            }
            let dir = match found {
                Step::Dir(dir) => dir,
                Step::NotDir(kind) => return Err(not_a_directory(kind, &rel)),
                Step::Absent => {
                    return Err(ChanError::Io(format!(
                        "the store directory {rel} went away as it was made"
                    )))
                }
            };
            if made || !self.is_anchored(&rel) {
                reach!(self.root(), &at, WalkSync)
                    .map_err(ChanError::from)
                    .and_then(|()| fs_ops::sync_dir_handle(&parent))
                    .map_err(|error| {
                        ChanError::Io(format!("syncing the store directory {at:?}: {error}"))
                    })?;
                self.anchor(rel.clone());
            }
            parent = Arc::new(dir);
            at = rel;
        }
        Ok((parent, at))
    }

    fn is_anchored(&self, rel: &str) -> bool {
        self.anchored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(rel)
    }

    fn anchor(&self, rel: String) {
        self.anchored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(rel);
    }

    /// Classify a store-relative path through the capability sandbox.
    ///
    /// A missing leaf is a normal value. Lexical traversal and mid-path
    /// symlink escapes remain typed errors.
    pub fn classify(&self, rel: &str) -> Result<WorkspacePath> {
        self.fs.classify_workspace_path(rel)
    }

    /// Atomically replace one record from caller-fed chunks, creating its
    /// parent directories.
    ///
    /// The target is untouched unless `feed` returns success and every chunk
    /// satisfies the selected budget and UTF-8 policy.
    pub fn write_atomic_stream<F>(
        &self,
        rel: &str,
        kind: AtomicWriteKind,
        feed: F,
    ) -> Result<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        self.fs.write_atomic_stream(rel, kind, feed)
    }

    /// Open one regular file for synchronous reads of at most
    /// [`BINARY_STREAM_CHUNK_SIZE`](crate::BINARY_STREAM_CHUNK_SIZE) bytes on
    /// the caller's thread.
    pub fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded(rel)
    }

    /// Read the whole of one file of the store, at most `max_bytes` of it,
    /// telling apart what is at its name ([`StrictRead`]); every other
    /// failure is the error, never an absence.
    ///
    /// The file's directory is reached by the walk that follows no link. The
    /// name is looked at without following it, before anything is opened,
    /// and then opened without following a link and without blocking on a
    /// special file, so an entry put there in between cannot hold the
    /// caller, and the handle itself must be a regular file. The bytes come
    /// through that one handle, and when they end the name must still hold
    /// the file that handle opened, else the read is an I/O failure.
    pub fn read_strict(&self, rel: &str, max_bytes: u64) -> Result<StrictRead> {
        let path = fs_ops::validate_rel(rel)?;
        let (dirs, leaf) = split_leaf(&path)?;
        let parent = match self.walk_existing(&dirs)? {
            Reach::Whole { dir, .. } => dir,
            Reach::Short { .. } => return Ok(StrictRead::Absent),
        };
        let failed = |error: io::Error| {
            ChanError::io_with_context(error, format!("reading sidecar record {rel}"))
        };
        let looked = match parent.symlink_metadata(leaf) {
            Ok(looked) => looked,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StrictRead::Absent),
            Err(error) => return Err(failed(error)),
        };
        if !looked.is_file() || looked.file_type().is_symlink() {
            return Ok(StrictRead::NotRegular(describe_cap_file_kind(
                &looked.file_type(),
            )));
        }
        let mut file = match reach!(self.root(), rel, ReadOpen)
            .and_then(|()| open_to_read(&parent, leaf))
        {
            Ok(Some(file)) => file,
            Ok(None) => return Ok(StrictRead::NotRegular("symlink")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StrictRead::Absent),
            Err(error) => return Err(failed(error)),
        };
        let opened = file.metadata().map_err(failed)?;
        if !opened.is_file() || opened.file_type().is_symlink() {
            return Ok(StrictRead::NotRegular(describe_cap_file_kind(
                &opened.file_type(),
            )));
        }
        if opened.len() > max_bytes {
            return Ok(StrictRead::OverBound { size: opened.len() });
        }
        let node = file_identity::node_of(&file).map_err(failed)?;
        let mut bytes = Vec::new();
        io::Read::read_to_end(
            &mut io::Read::take(&mut file, max_bytes.saturating_add(1)),
            &mut bytes,
        )
        .map_err(failed)?;
        let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if read > max_bytes {
            return Ok(StrictRead::OverBound { size: read });
        }
        reach!(self.root(), rel, ReadEnd).map_err(failed)?;
        match file_identity::file_at(&parent, leaf) {
            Ok(Some(now)) if now.node() == node => Ok(StrictRead::Bytes(bytes)),
            Ok(_) => Err(ChanError::Io(format!(
                "sidecar record {rel} changed while it was read"
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(ChanError::Io(format!(
                "sidecar record {rel} was removed while it was read"
            ))),
            Err(error) => Err(failed(error)),
        }
    }

    /// Every record under the store-relative directory `dir`, at any depth.
    /// A missing `dir` lists nothing, and one that cannot be listed is the
    /// error.
    ///
    /// Only regular files are records: a symlink, a FIFO or another special
    /// file in the store is skipped, never followed, and so is a name that
    /// is not UTF-8 (no record is named so) or an atomic writer's temporary.
    /// Each directory is held to the facade's one-level listing cap. A
    /// directory under `dir` that cannot be listed, a directory (`dir`
    /// included) whose listing skipped an entry it could not read, and an
    /// entry that cannot be looked at, is logged and named in
    /// [`SidecarListing::unreadable`]: it costs the records under it, never
    /// the rest, and the caller knows the listing may be short.
    pub fn list(&self, dir: &str) -> Result<SidecarListing> {
        let mut listing = SidecarListing::default();
        match self.fs.classify_workspace_path(dir)? {
            WorkspacePath::Directory(_) => self.list_into(dir, &mut listing)?,
            WorkspacePath::Missing => {}
            WorkspacePath::Regular(_) | WorkspacePath::Special(_) => {
                return Err(ChanError::Io(format!(
                    "sidecar record directory {dir} is not a directory"
                )));
            }
        }
        Ok(listing)
    }

    /// The records under `dir`, which must list; what is under it and
    /// cannot be read is named as unreadable.
    fn list_into(&self, dir: &str, listing: &mut SidecarListing) -> Result<()> {
        let listed = self.fs.list_counted(
            dir,
            ListPolicy {
                hide_internal_top_level: false,
                skip_non_utf8: true,
            },
        )?;
        if listed.unread > 0 {
            tracing::warn!(
                dir,
                unread = listed.unread,
                "a sidecar record directory has entries that could not be read"
            );
            listing.unreadable.push(format!("{dir}/"));
        }
        for entry in listed.entries {
            let rel = format!("{dir}/{}", entry.name);
            match self.fs.classify_workspace_path(&rel) {
                Ok(WorkspacePath::Regular(_)) => listing.records.push(rel),
                Ok(WorkspacePath::Directory(_)) => {
                    if let Err(error) = self.list_into(&rel, listing) {
                        tracing::warn!(dir = rel, %error, "skipping a sidecar record directory");
                        listing.unreadable.push(format!("{rel}/"));
                    }
                }
                // Gone since the listing, or not a record.
                Ok(WorkspacePath::Missing | WorkspacePath::Special(_)) => {}
                Err(error) => {
                    tracing::warn!(entry = rel, %error, "skipping a sidecar record entry");
                    listing.unreadable.push(rel);
                }
            }
        }
        Ok(())
    }

    /// Create the file `rel` names, write `first_bytes` to it and make all of
    /// it durable, answering the handle that alone appends to the file
    /// ([`AppendHandle`]).
    ///
    /// In this order: the making walk anchors every directory from the
    /// file's own up to the store's root; a regular file at the name is
    /// removed first, by [`remove_reported`](Self::remove_reported), which
    /// must be `Done`, and anything else there is refused and left; the file
    /// is created relative to its directory's handle, exclusively and
    /// without following a link, so a creation never truncates a file
    /// another name holds; `first_bytes` are written, the file is synced
    /// (`sync_all`) and then its directory.
    ///
    /// `Done`: all of it returned success. `NotDone`: a stage before the
    /// exclusive create, or the create itself, failed. `Unknown`: the create
    /// succeeded and a later stage failed; the file is closed and no handle
    /// is answered.
    pub fn create_exclusive(&self, rel: &str, first_bytes: &[u8]) -> Outcome<AppendHandle> {
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (parent, dir_rel, leaf) = match self.clear_for_create(rel, &path) {
            Ok(cleared) => cleared,
            Err(error) => return Outcome::NotDone(error),
        };
        let failed = |error: io::Error, doing: &str| {
            ChanError::io_with_context(error, format!("{doing} sidecar record {rel}"))
        };
        let mut file =
            match reach!(self.root(), rel, Create).and_then(|()| create_new(&parent, leaf)) {
                Ok(file) => file,
                Err(error) => return Outcome::NotDone(failed(error, "creating")),
            };
        if let Err(error) = reach!(self.root(), rel, FirstWrite)
            .and_then(|()| io::Write::write_all(&mut file, first_bytes))
        {
            return Outcome::Unknown(failed(error, "writing"));
        }
        if let Err(error) = reach!(self.root(), rel, FileSync).and_then(|()| file.sync_all()) {
            return Outcome::Unknown(failed(error, "syncing"));
        }
        if let Err(error) = reach!(self.root(), &dir_rel, DirSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_handle(&parent))
        {
            return Outcome::Unknown(ChanError::Io(format!(
                "syncing the directory of sidecar record {rel}: {error}"
            )));
        }
        Outcome::Done(AppendHandle {
            file: Some(file),
            written: u64::try_from(first_bytes.len()).unwrap_or(u64::MAX),
            rel: rel.to_string(),
            #[cfg(any(test, feature = "test-hooks"))]
            root: self.root().to_path_buf(),
        })
    }

    /// The stages of a creation before its exclusive create: walk to the
    /// directory of the file `path` names, making and anchoring it, and
    /// remove a regular file at the name. Answers that directory, its
    /// store-relative path and the leaf, or why the creation stops.
    fn clear_for_create<'p>(
        &self,
        rel: &str,
        path: &'p Path,
    ) -> Result<(Arc<Dir>, String, &'p OsStr)> {
        let (dirs, leaf) = split_leaf(path)?;
        let (parent, dir_rel) = self.walk_making(&dirs)?;
        match parent.symlink_metadata(leaf) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(ChanError::io_with_context(
                    error,
                    format!("looking at sidecar record {rel}"),
                ))
            }
            Ok(_) => {
                reach!(self.root(), rel, RemoveBeforeCreate).map_err(|error| {
                    ChanError::io_with_context(error, format!("removing sidecar record {rel}"))
                })?;
                self.remove_in(&parent, &dir_rel, rel, leaf).into_result()?;
            }
        }
        Ok((parent, dir_rel, leaf))
    }

    /// Remove the regular file `rel` names and make its absence durable,
    /// answering what is known of it. The file's directory is reached by the
    /// walk that follows no link.
    ///
    /// `Done`: the unlink succeeded, or the name was already absent, and
    /// then the sync of the name's directory returned success. A removal
    /// always syncs, an absent name included; where a directory on the way
    /// is absent too, it syncs the deepest one that exists.
    ///
    /// `NotDone`: nothing was removed. The name holds something other than a
    /// regular file, which is refused and left; the walk refused a component
    /// that is not a directory; or the unlink failed and a look that follows
    /// nothing still finds the entry.
    ///
    /// `Unknown`: anything else, as an unlink that succeeded followed by a
    /// sync that failed, or an unlink that failed followed by a look that
    /// cannot say.
    pub fn remove_reported(&self, rel: &str) -> Outcome<()> {
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (dirs, leaf) = match split_leaf(&path) {
            Ok(split) => split,
            Err(error) => return Outcome::NotDone(error),
        };
        match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, rel: dir_rel }) => self.remove_in(&dir, &dir_rel, rel, leaf),
            Ok(Reach::Short { dir, rel: dir_rel }) => self.sync_removal(&dir, &dir_rel),
            Err(error) => Outcome::NotDone(error),
        }
    }

    /// Remove the regular file `leaf` names in `parent`, the store's
    /// directory at `dir_rel`, as [`remove_reported`](Self::remove_reported)
    /// answers.
    fn remove_in(&self, parent: &Dir, dir_rel: &str, rel: &str, leaf: &OsStr) -> Outcome<()> {
        let failed = |error: io::Error, doing: &str| {
            ChanError::io_with_context(error, format!("{doing} sidecar record {rel}"))
        };
        match parent.symlink_metadata(leaf) {
            Ok(looked) if looked.is_file() && !looked.file_type().is_symlink() => {}
            Ok(looked) => {
                return Outcome::NotDone(ChanError::SpecialFile {
                    kind: describe_cap_file_kind(&looked.file_type()).to_string(),
                    path: PathBuf::from(rel),
                })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.sync_removal(parent, dir_rel)
            }
            Err(error) => return Outcome::NotDone(failed(error, "looking at")),
        }
        match reach!(self.root(), rel, Unlink).and_then(|()| parent.remove_file(leaf)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                let error = failed(error, "removing");
                return match parent.symlink_metadata(leaf) {
                    Ok(_) => Outcome::NotDone(error),
                    Err(_) => Outcome::Unknown(error),
                };
            }
        }
        self.sync_removal(parent, dir_rel)
    }

    /// Sync the store's directory `dir`, at `dir_rel`, so that a removal in
    /// it, or under it, is durable.
    fn sync_removal(&self, dir: &Dir, dir_rel: &str) -> Outcome<()> {
        match reach!(self.root(), dir_rel, UnlinkDirSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_handle(dir))
        {
            Ok(()) => Outcome::Done(()),
            Err(error) => Outcome::Unknown(ChanError::Io(format!(
                "syncing the store directory {dir_rel:?}: {error}"
            ))),
        }
    }

    /// Remove one record and make its absence durable in its directory:
    /// [`remove_reported`](Self::remove_reported), with `Done` as `Ok` and
    /// the error of any other outcome as the error. A record already gone is
    /// removed, its directory synced all the same, and anything but a
    /// regular file at `rel` is refused and left in place.
    pub fn remove(&self, rel: &str) -> Result<()> {
        self.remove_reported(rel).into_result()
    }

    /// Move one record to `to`, a name nothing in the store holds, creating
    /// its parent directories, and make the move durable in both
    /// directories. Anything but a regular file at `from` is refused and
    /// left; an entry at `to` is never replaced: the move is then
    /// `PathAlreadyExists` and the record stays where it was.
    pub fn move_record(&self, from: &str, to: &str) -> Result<()> {
        match self.fs.classify_workspace_path(from)? {
            WorkspacePath::Regular(_) => {}
            WorkspacePath::Missing => {
                return Err(ChanError::NotFound(format!("sidecar record {from}")));
            }
            WorkspacePath::Directory(_) | WorkspacePath::Special(_) => {
                return Err(ChanError::Io(format!(
                    "sidecar record {from} is not a regular file"
                )));
            }
        }
        self.fs.rename(from, to)?;
        for rel in [to, from] {
            let (dir, rel_path) = self.fs.resolve_io(rel)?;
            match rel_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                Some(parent) => {
                    let parent = dir.open_dir(parent).map_err(|error| {
                        ChanError::io_with_context(error, format!("opening the directory of {rel}"))
                    })?;
                    crate::fs_ops::sync_dir_handle(&parent)?;
                }
                None => crate::fs_ops::sync_dir_handle(&dir)?,
            }
        }
        Ok(())
    }
}

/// A test's view of the stages of the store's durable operations: an
/// observer registered here is called on the operation's own thread just
/// before each stage, with the store's root as it was given
/// ([`SidecarStore::root`](crate::SidecarStore::root)), a store-relative path
/// and the [`Stage`](crate::sidecar_store::stages::Stage). An error it
/// answers is that stage's failure, and it may block to hold the operation
/// there. Every observer sees every store's stages, so a test filters by its
/// own store's root; dropping the guard
/// [`observe`](crate::sidecar_store::stages::observe) returns unregisters the
/// observer.
///
/// Compiled for this crate's tests and for downstream test builds that enable
/// `test-hooks`.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod stages {
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};

    /// A stage of a durable operation of a
    /// [`SidecarStore`](crate::SidecarStore), and the store-relative path it
    /// is named with.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Stage {
        /// A making walk's `mkdir` of a directory, named by that directory.
        WalkMkdir,
        /// A making walk's sync of a directory, which anchors the directory
        /// the walk found or made in it, named by the directory synced: the
        /// empty path is the store's root.
        WalkSync,
        /// A strict read's open of its file, named by the file.
        ReadOpen,
        /// A strict read's end, every byte read and the name not yet looked
        /// at again, named by the file.
        ReadEnd,
        /// A creation's removal of the file it found at its name, named by
        /// the file. The removal's own stages follow.
        RemoveBeforeCreate,
        /// A creation's exclusive create, named by the file.
        Create,
        /// A creation's write of its first bytes, named by the file.
        FirstWrite,
        /// A creation's sync of its file, named by the file.
        FileSync,
        /// A creation's sync of its file's directory, named by the directory.
        DirSync,
        /// An append's write, named by the file. A failure here issues no
        /// write.
        AppendWrite,
        /// An append's sync of its file, named by the file.
        AppendSync,
        /// A removal's unlink, named by the file.
        Unlink,
        /// A removal's sync of a directory, named by the directory: the
        /// name's own, or the deepest that exists when that one is absent.
        UnlinkDirSync,
    }

    type Observer = Arc<dyn Fn(&Path, &str, Stage) -> io::Result<()> + Send + Sync>;

    static OBSERVERS: LazyLock<Mutex<Vec<(u64, Observer)>>> = LazyLock::new(Default::default);
    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// Unregisters its observer when dropped.
    #[must_use = "the observer is unregistered when the guard drops"]
    pub struct Observing(u64);

    impl Drop for Observing {
        fn drop(&mut self) {
            OBSERVERS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(id, _)| *id != self.0);
        }
    }

    /// Call `observer` before every stage of every store's durable
    /// operations until the guard drops.
    pub fn observe(
        observer: impl Fn(&Path, &str, Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Observing {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        OBSERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, Arc::new(observer)));
        Observing(id)
    }

    /// Call every observer for `stage`, outside the registry's lock so that
    /// one may block; the first error is the stage's failure.
    pub(super) fn reach(root: &Path, rel: &str, stage: Stage) -> io::Result<()> {
        let observers: Vec<Observer> = OBSERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(_, observer)| Arc::clone(observer))
            .collect();
        let mut answer = Ok(());
        for observer in observers {
            let answered = observer(root, rel, stage);
            if answer.is_ok() {
                answer = answered;
            }
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::stages::{self, Stage};
    use super::*;

    fn store() -> (tempfile::TempDir, SidecarStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SidecarStore::open(dir.path().join("records"), 1 << 20).unwrap();
        (dir, store)
    }

    fn write(store: &SidecarStore, rel: &str, bytes: &[u8]) {
        store
            .write_atomic_stream(rel, AtomicWriteKind::Bytes, |sink| sink.write_chunk(bytes))
            .unwrap();
    }

    fn sorted(mut records: Vec<String>) -> Vec<String> {
        records.sort();
        records
    }

    /// The stages one store's durable operations reached, in order, each
    /// with the path it was named with.
    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<(String, Stage)>>>);

    impl Seen {
        fn take(&self) -> Vec<(String, Stage)> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    /// Watch the stages of `store`'s durable operations until the guard
    /// drops: `act` runs at each, and an error it answers fails that stage.
    fn watch(
        store: &SidecarStore,
        act: impl Fn(&str, Stage) -> io::Result<()> + Send + Sync + 'static,
    ) -> (Seen, stages::Observing) {
        let root = store.root().to_path_buf();
        let seen = Seen::default();
        let log = seen.clone();
        let observing = stages::observe(move |at, rel, stage| {
            if at != root {
                return Ok(());
            }
            log.0.lock().unwrap().push((rel.to_string(), stage));
            act(rel, stage)
        });
        (seen, observing)
    }

    fn at(rel: &str, stage: Stage) -> (String, Stage) {
        (rel.to_string(), stage)
    }

    /// Run `work` on a thread of its own and answer what it answers, failing
    /// the test when it has not answered in ten seconds, as an open that
    /// blocks would not.
    #[cfg(unix)]
    fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (sent, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(work());
        });
        answer
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the operation answers within its bound")
    }

    #[cfg(unix)]
    fn mkfifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo {}: {status}", path.display());
    }

    /// The kind of what is at `path`, looked at without following it.
    #[cfg(unix)]
    fn kind(path: &Path) -> &'static str {
        crate::fs_ops::describe_file_kind(&std::fs::symlink_metadata(path).unwrap().file_type())
    }

    /// A strict read answers an absent directory on the way and an absent
    /// name as absence, the bytes of a file within the bound, the size of
    /// one over it, and a file where a directory should be as an error.
    #[test]
    fn a_strict_read_answers_absent_bytes_or_over_the_bound() {
        let (_dir, store) = store();
        let rel = "v1/documents/a.md.journal";
        assert_eq!(store.read_strict(rel, 1024).unwrap(), StrictRead::Absent);
        write(&store, rel, b"hello");
        assert_eq!(
            store.read_strict(rel, 1024).unwrap(),
            StrictRead::Bytes(b"hello".to_vec())
        );
        assert_eq!(
            store.read_strict(rel, 5).unwrap(),
            StrictRead::Bytes(b"hello".to_vec())
        );
        assert_eq!(
            store.read_strict(rel, 4).unwrap(),
            StrictRead::OverBound { size: 5 }
        );
        assert_eq!(
            store
                .read_strict("v1/documents/b.md.journal", 1024)
                .unwrap(),
            StrictRead::Absent
        );
        assert!(matches!(
            store.read_strict("v1/documents/a.md.journal/c.md.journal", 1024),
            Err(ChanError::SpecialFile { .. })
        ));
        assert!(store.read_strict("../outside.json", 1024).is_err());
    }

    /// A symbolic link, a directory and a FIFO at a file's name are not
    /// regular files: each is refused and left where it is, nothing is
    /// followed, and no open blocks.
    #[cfg(unix)]
    #[test]
    fn a_link_a_directory_or_a_fifo_at_the_name_is_refused_and_left() {
        let (dir, store) = store();
        let store = Arc::new(store);
        let docs = dir.path().join("records/v1/documents");
        write(&store, "v1/documents/target.md.json", b"target");
        std::os::unix::fs::symlink("target.md.json", docs.join("link.journal")).unwrap();
        std::fs::create_dir(docs.join("dir.journal")).unwrap();
        mkfifo(&docs.join("fifo.journal"));
        for (name, expected) in [
            ("link.journal", "symlink"),
            ("dir.journal", "directory"),
            ("fifo.journal", "fifo"),
        ] {
            let rel = format!("v1/documents/{name}");
            let (reader, read_rel) = (Arc::clone(&store), rel.clone());
            let read = bounded(move || reader.read_strict(&read_rel, 1 << 20));
            assert_eq!(read.unwrap(), StrictRead::NotRegular(expected), "{name}");
            let (creator, create_rel) = (Arc::clone(&store), rel.clone());
            let created = bounded(move || creator.create_exclusive(&create_rel, b"mine"));
            assert!(
                matches!(created, Outcome::NotDone(ChanError::SpecialFile { .. })),
                "{name}: {created:?}"
            );
            let remover = Arc::clone(&store);
            let removed = bounded(move || remover.remove_reported(&rel));
            assert!(
                matches!(removed, Outcome::NotDone(ChanError::SpecialFile { .. })),
                "{name}: {removed:?}"
            );
            assert_eq!(kind(&docs.join(name)), expected, "{name} is left");
        }
        assert_eq!(
            std::fs::read(docs.join("target.md.json")).unwrap(),
            b"target"
        );
    }

    /// An entry put at the name after the read looked at it, just before it
    /// opens it, is not read: a symbolic link is not followed, a FIFO does
    /// not hold the open, and the handle of a directory is refused.
    #[cfg(unix)]
    #[test]
    fn an_entry_put_at_the_name_before_the_read_opens_it_is_not_read() {
        let (dir, store) = store();
        let store = Arc::new(store);
        let docs = dir.path().join("records/v1/documents");
        let rel = "v1/documents/a.journal";
        write(&store, "v1/documents/target.md.json", b"target");
        for expected in ["symlink", "fifo", "directory"] {
            write(&store, rel, b"mine");
            let name = docs.join("a.journal");
            let (seen, _watching) = watch(&store, move |_, stage| {
                if stage == Stage::ReadOpen {
                    std::fs::remove_file(&name)?;
                    match expected {
                        "symlink" => std::os::unix::fs::symlink("target.md.json", &name)?,
                        "fifo" => mkfifo(&name),
                        _ => std::fs::create_dir(&name)?,
                    }
                }
                Ok(())
            });
            let reader = Arc::clone(&store);
            let read = bounded(move || reader.read_strict(rel, 1 << 20));
            assert_eq!(read.unwrap(), StrictRead::NotRegular(expected));
            assert!(seen.take().contains(&at(rel, Stage::ReadOpen)));
            let name = docs.join("a.journal");
            if expected == "directory" {
                std::fs::remove_dir(&name).unwrap();
            } else {
                std::fs::remove_file(&name).unwrap();
            }
        }
        assert_eq!(
            std::fs::read(docs.join("target.md.json")).unwrap(),
            b"target"
        );
    }

    /// A symbolic link at a directory on the way to a file is refused, and
    /// nothing under its target is read, made or removed.
    #[cfg(unix)]
    #[test]
    fn a_link_on_the_way_to_a_name_is_refused_and_never_followed() {
        let (dir, store) = store();
        let v1 = dir.path().join("records/v1");
        write(&store, "v1/elsewhere/a.journal", b"theirs");
        std::os::unix::fs::symlink("elsewhere", v1.join("linked")).unwrap();
        let read = store.read_strict("v1/linked/a.journal", 1 << 20);
        assert!(
            matches!(read, Err(ChanError::SpecialFile { .. })),
            "{read:?}"
        );
        for name in ["a.journal", "b.journal"] {
            let created = store.create_exclusive(&format!("v1/linked/{name}"), b"mine");
            assert!(
                matches!(created, Outcome::NotDone(ChanError::SpecialFile { .. })),
                "{name}: {created:?}"
            );
        }
        assert!(!v1.join("elsewhere/b.journal").exists());
        let removed = store.remove_reported("v1/linked/a.journal");
        assert!(
            matches!(removed, Outcome::NotDone(ChanError::SpecialFile { .. })),
            "{removed:?}"
        );
        assert_eq!(
            std::fs::read(v1.join("elsewhere/a.journal")).unwrap(),
            b"theirs"
        );
        assert_eq!(kind(&v1.join("linked")), "symlink");
    }

    /// Another file renamed over the name as the read ends is neither file's
    /// bytes: the read is an I/O failure.
    #[cfg(unix)]
    #[test]
    fn a_name_swapped_during_a_read_is_an_io_failure() {
        let (dir, store) = store();
        let docs = dir.path().join("records/v1/documents");
        let rel = "v1/documents/a.journal";
        write(&store, rel, b"mine");
        std::fs::write(docs.join("swap"), b"theirs").unwrap();
        let (from, to) = (docs.join("swap"), docs.join("a.journal"));
        let (seen, watching) = watch(&store, move |_, stage| {
            if stage == Stage::ReadEnd {
                std::fs::rename(&from, &to)?;
            }
            Ok(())
        });
        let read = store.read_strict(rel, 1 << 20);
        assert!(matches!(read, Err(ChanError::Io(_))), "{read:?}");
        assert!(seen.take().contains(&at(rel, Stage::ReadEnd)));
        drop(watching);
        assert_eq!(
            store.read_strict(rel, 1 << 20).unwrap(),
            StrictRead::Bytes(b"theirs".to_vec())
        );
    }

    fn done<T: std::fmt::Debug>(outcome: Outcome<T>) -> T {
        match outcome {
            Outcome::Done(value) => value,
            other => panic!("not done: {other:?}"),
        }
    }

    /// An observer act that fails `stage` when it is named with `rel`.
    fn fail_at(
        rel: impl Into<String>,
        stage: Stage,
    ) -> impl Fn(&str, Stage) -> io::Result<()> + Send + Sync + 'static {
        let rel = rel.into();
        move |at, reached| {
            if at == rel && reached == stage {
                Err(io::Error::other("injected failure"))
            } else {
                Ok(())
            }
        }
    }

    fn nothing(_: &str, _: Stage) -> io::Result<()> {
        Ok(())
    }

    /// A creation removes the file at its name and makes another, so a file
    /// another name holds keeps its bytes; and a file put at the name after
    /// that removal fails the exclusive create and keeps its bytes too.
    #[cfg(unix)]
    #[test]
    fn a_creation_never_truncates_a_file_another_name_holds() {
        use std::os::unix::fs::MetadataExt as _;
        let (dir, store) = store();
        let rel = "v1/documents/a.md.journal";
        let name = dir.path().join("records").join(rel);
        let kept = dir.path().join("kept");
        write(&store, rel, b"old");
        std::fs::hard_link(&name, &kept).unwrap();
        let (seen, watching) = watch(&store, nothing);
        let handle = done(store.create_exclusive(rel, b"new"));
        assert_eq!(
            seen.take(),
            vec![
                at("", Stage::WalkSync),
                at("v1", Stage::WalkSync),
                at(rel, Stage::RemoveBeforeCreate),
                at(rel, Stage::Unlink),
                at("v1/documents", Stage::UnlinkDirSync),
                at(rel, Stage::Create),
                at(rel, Stage::FirstWrite),
                at(rel, Stage::FileSync),
                at("v1/documents", Stage::DirSync),
            ]
        );
        drop((handle, watching));
        assert_eq!(std::fs::read(&kept).unwrap(), b"old");
        assert_eq!(std::fs::read(&name).unwrap(), b"new");
        assert_ne!(
            std::fs::metadata(&kept).unwrap().ino(),
            std::fs::metadata(&name).unwrap().ino()
        );

        let theirs = dir.path().join("theirs");
        std::fs::write(&theirs, b"theirs").unwrap();
        let (planted, from) = (name.clone(), theirs.clone());
        let (seen, _watching) = watch(&store, move |_, stage| {
            if stage == Stage::Create {
                std::fs::hard_link(&from, &planted)?;
            }
            Ok(())
        });
        let created = store.create_exclusive(rel, b"mine");
        assert!(matches!(created, Outcome::NotDone(_)), "{created:?}");
        assert!(seen.take().contains(&at(rel, Stage::Create)));
        assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs");
        assert_eq!(std::fs::read(&name).unwrap(), b"theirs");
    }

    /// The first creation of a file two new directories down makes and
    /// anchors each directory in the order it made them, then syncs the
    /// file and its directory.
    #[test]
    fn a_first_creation_syncs_each_directory_it_made_then_the_file_then_its_directory() {
        let (_dir, store) = store();
        let rel = "a/b/c.journal";
        let (seen, _watching) = watch(&store, nothing);
        let handle = done(store.create_exclusive(rel, b"first"));
        assert_eq!(
            seen.take(),
            vec![
                at("a", Stage::WalkMkdir),
                at("", Stage::WalkSync),
                at("a/b", Stage::WalkMkdir),
                at("a", Stage::WalkSync),
                at(rel, Stage::Create),
                at(rel, Stage::FirstWrite),
                at(rel, Stage::FileSync),
                at("a/b", Stage::DirSync),
            ]
        );
        assert_eq!(handle.written(), 5);
    }

    /// A directory whose parent's sync failed is not anchored: the creation
    /// is not done, and its retry syncs that parent again before it goes on.
    #[test]
    fn a_directory_whose_parent_sync_failed_is_synced_again_before_the_retry_creates() {
        let (dir, store) = store();
        let rel = "a/b/c.journal";
        let once = std::sync::atomic::AtomicBool::new(true);
        let (seen, _watching) = watch(&store, move |at, stage| {
            if at.is_empty()
                && stage == Stage::WalkSync
                && once.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(io::Error::other("injected failure"));
            }
            Ok(())
        });
        let failed = store.create_exclusive(rel, b"first");
        assert!(matches!(failed, Outcome::NotDone(_)), "{failed:?}");
        assert_eq!(
            seen.take(),
            vec![at("a", Stage::WalkMkdir), at("", Stage::WalkSync)]
        );
        assert!(!dir.path().join("records/a/b").exists());
        let _handle = done(store.create_exclusive(rel, b"first"));
        assert_eq!(
            seen.take(),
            vec![
                at("", Stage::WalkSync),
                at("a/b", Stage::WalkMkdir),
                at("a", Stage::WalkSync),
                at(rel, Stage::Create),
                at(rel, Stage::FirstWrite),
                at(rel, Stage::FileSync),
                at("a/b", Stage::DirSync),
            ]
        );
    }

    /// A creation that finds a directory another creation made, and has not
    /// yet anchored, anchors it itself before it is done.
    #[test]
    fn a_creation_beside_a_paused_one_syncs_the_directory_it_found_itself() {
        use std::sync::mpsc;
        use std::time::Duration;
        const PAUSED: &str = "paused-creation";
        let (_dir, store) = store();
        let store = Arc::new(store);
        let (paused_at, paused) = mpsc::channel::<()>();
        let (resume, resumed) = mpsc::channel::<()>();
        let resumed = Mutex::new(resumed);
        let root = store.root().to_path_buf();
        let sibling = Seen::default();
        let log = sibling.clone();
        let _watching = stages::observe(move |at, rel, stage| {
            if at != root {
                return Ok(());
            }
            if std::thread::current().name() != Some(PAUSED) {
                log.0.lock().unwrap().push((rel.to_string(), stage));
            } else if rel.is_empty() && stage == Stage::WalkSync {
                // `a` is made and its parent not yet synced.
                let _ = paused_at.send(());
                resumed
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(io::Error::other)?;
            }
            Ok(())
        });
        let creator = Arc::clone(&store);
        let first = std::thread::Builder::new()
            .name(PAUSED.to_string())
            .spawn(move || creator.create_exclusive("a/b/c.journal", b"first"))
            .unwrap();
        paused
            .recv_timeout(Duration::from_secs(10))
            .expect("the first creation pauses after making `a`");
        let beside = "a/d.journal";
        let _beside = done(store.create_exclusive(beside, b"second"));
        assert_eq!(
            sibling.take(),
            vec![
                at("", Stage::WalkSync),
                at(beside, Stage::Create),
                at(beside, Stage::FirstWrite),
                at(beside, Stage::FileSync),
                at("a", Stage::DirSync),
            ]
        );
        resume.send(()).unwrap();
        let _first = done(first.join().unwrap());
    }

    /// A creation under directories the store anchored syncs no directory
    /// but its file's own.
    #[test]
    fn a_creation_under_anchored_directories_syncs_only_its_files_directory() {
        let (_dir, store) = store();
        drop(done(store.create_exclusive("a/b/c.journal", b"first")));
        let rel = "a/b/d.journal";
        let (seen, _watching) = watch(&store, nothing);
        let _handle = done(store.create_exclusive(rel, b"second"));
        assert_eq!(
            seen.take(),
            vec![
                at(rel, Stage::Create),
                at(rel, Stage::FirstWrite),
                at(rel, Stage::FileSync),
                at("a/b", Stage::DirSync),
            ]
        );
    }

    /// A directory the store anchored, removed from outside and made again
    /// by the walk, is synced in its parent: the walk made it.
    #[test]
    fn a_directory_the_walk_makes_again_is_synced_though_it_was_anchored() {
        let (dir, store) = store();
        let rel = "a/b/c.journal";
        drop(done(store.create_exclusive(rel, b"first")));
        std::fs::remove_dir_all(dir.path().join("records/a/b")).unwrap();
        let (seen, _watching) = watch(&store, nothing);
        let _handle = done(store.create_exclusive(rel, b"again"));
        assert_eq!(
            seen.take(),
            vec![
                at("a/b", Stage::WalkMkdir),
                at("a", Stage::WalkSync),
                at(rel, Stage::Create),
                at(rel, Stage::FirstWrite),
                at(rel, Stage::FileSync),
                at("a/b", Stage::DirSync),
            ]
        );
    }

    /// A removal syncs the name's directory whether it unlinked the file or
    /// found the name absent, and is done.
    #[test]
    fn removing_an_absent_name_syncs_its_directory_and_is_done() {
        let (_dir, store) = store();
        let rel = "a/b/c.journal";
        drop(done(store.create_exclusive(rel, b"first")));
        let (seen, _watching) = watch(&store, nothing);
        done(store.remove_reported(rel));
        assert_eq!(
            seen.take(),
            vec![at(rel, Stage::Unlink), at("a/b", Stage::UnlinkDirSync)]
        );
        done(store.remove_reported(rel));
        assert_eq!(seen.take(), vec![at("a/b", Stage::UnlinkDirSync)]);
    }

    /// A removal under a directory that is absent syncs the deepest
    /// directory on the way that exists, the store's root included, and is
    /// done; a file where a directory should be is refused, not absent.
    #[test]
    fn a_removal_under_an_absent_parent_syncs_the_deepest_directory_that_exists() {
        let (_dir, store) = store();
        drop(done(store.create_exclusive("a/b/c.journal", b"first")));
        let (seen, _watching) = watch(&store, nothing);
        done(store.remove_reported("a/b/gone/deeper/c.journal"));
        assert_eq!(seen.take(), vec![at("a/b", Stage::UnlinkDirSync)]);
        done(store.remove_reported("z/c.journal"));
        assert_eq!(seen.take(), vec![at("", Stage::UnlinkDirSync)]);
        let removed = store.remove_reported("a/b/c.journal/d.journal");
        assert!(
            matches!(removed, Outcome::NotDone(ChanError::SpecialFile { .. })),
            "{removed:?}"
        );
        assert_eq!(seen.take(), Vec::new());
    }

    /// A creation that fails before its exclusive create succeeded is not
    /// done and leaves nothing at its name: the walk's sync failed, the
    /// removal of the file at the name was not done, or the create failed.
    #[test]
    fn a_creation_that_fails_before_its_create_is_not_done_and_leaves_nothing() {
        let (dir, store) = store();
        let rel = "a/b/c.journal";
        for (failing, stage, old) in [
            ("", Stage::WalkSync, false),
            ("a/b", Stage::UnlinkDirSync, true),
            (rel, Stage::Create, false),
        ] {
            if old {
                write(&store, rel, b"old");
            }
            let (seen, _watching) = watch(&store, fail_at(failing, stage));
            let created = store.create_exclusive(rel, b"new");
            assert!(
                matches!(created, Outcome::NotDone(_)),
                "{stage:?}: {created:?}"
            );
            let seen = seen.take();
            assert!(seen.contains(&at(failing, stage)), "{seen:?}");
            assert_eq!(
                seen.contains(&at(rel, Stage::Create)),
                stage == Stage::Create,
                "{seen:?}"
            );
            assert!(!dir.path().join("records").join(rel).exists(), "{stage:?}");
        }
    }

    /// A creation that fails after its exclusive create succeeded, at its
    /// first write, its file's sync or its directory's sync, is unknown and
    /// answers no handle.
    #[test]
    fn a_creation_that_fails_after_its_create_is_unknown() {
        let (dir, store) = store();
        for (name, stage) in [
            ("w.journal", Stage::FirstWrite),
            ("f.journal", Stage::FileSync),
            ("d.journal", Stage::DirSync),
        ] {
            let rel = format!("a/{name}");
            let failing = if stage == Stage::DirSync {
                "a".to_string()
            } else {
                rel.clone()
            };
            let (seen, _watching) = watch(&store, fail_at(failing.clone(), stage));
            let created = store.create_exclusive(&rel, b"x");
            assert!(
                matches!(created, Outcome::Unknown(_)),
                "{stage:?}: {created:?}"
            );
            assert!(seen.take().contains(&at(&failing, stage)));
            assert!(dir.path().join("records").join(&rel).exists(), "{stage:?}");
        }
    }

    /// An append that fails before its write issues none and is not done,
    /// and the handle appends after it; one whose sync fails is unknown.
    #[test]
    fn an_append_is_not_done_before_its_write_and_unknown_after_it() {
        let (dir, store) = store();
        let rel = "a/b.journal";
        let path = dir.path().join("records").join(rel);
        let mut handle = done(store.create_exclusive(rel, b"one"));
        {
            let (seen, _watching) = watch(&store, fail_at(rel, Stage::AppendWrite));
            let appended = handle.append(b"two");
            assert!(matches!(appended, Outcome::NotDone(_)), "{appended:?}");
            assert_eq!(seen.take(), vec![at(rel, Stage::AppendWrite)]);
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        done(handle.append(b"two"));
        assert_eq!(std::fs::read(&path).unwrap(), b"onetwo");
        let (seen, _watching) = watch(&store, fail_at(rel, Stage::AppendSync));
        let appended = handle.append(b"three");
        assert!(matches!(appended, Outcome::Unknown(_)), "{appended:?}");
        assert_eq!(
            seen.take(),
            vec![at(rel, Stage::AppendWrite), at(rel, Stage::AppendSync)]
        );
    }

    /// An append whose write is issued and fails is unknown: the handle's
    /// descriptor is made read-only at the write stage, so the write itself
    /// fails.
    #[cfg(unix)]
    #[test]
    fn an_append_whose_write_fails_is_unknown() {
        use std::os::fd::AsRawFd as _;
        let (dir, store) = store();
        let rel = "a/b.journal";
        let mut handle = done(store.create_exclusive(rel, b"one"));
        let fd = handle.raw_fd().expect("an open handle");
        let (seen, _watching) = watch(&store, move |_, stage| {
            if stage == Stage::AppendWrite {
                let read_only = std::fs::File::open("/dev/null")?;
                // SAFETY: both descriptors are open; `dup2` points the
                // handle's descriptor at `/dev/null`, read-only, and the
                // handle closes it as it closed its file.
                if unsafe { libc::dup2(read_only.as_raw_fd(), fd) } < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
        let appended = handle.append(b"two");
        assert!(matches!(appended, Outcome::Unknown(_)), "{appended:?}");
        assert_eq!(seen.take(), vec![at(rel, Stage::AppendWrite)]);
        assert_eq!(
            std::fs::read(dir.path().join("records").join(rel)).unwrap(),
            b"one"
        );
    }

    /// After an append whose outcome is unknown the handle writes nothing
    /// again: the next append is not done and the file keeps what it held.
    #[test]
    fn an_append_after_an_unknown_one_writes_nothing() {
        let (dir, store) = store();
        let rel = "a/b.journal";
        let path = dir.path().join("records").join(rel);
        let mut handle = done(store.create_exclusive(rel, b"one"));
        {
            let (seen, _watching) = watch(&store, fail_at(rel, Stage::AppendSync));
            let appended = handle.append(b"two");
            assert!(matches!(appended, Outcome::Unknown(_)), "{appended:?}");
            assert_eq!(
                seen.take(),
                vec![at(rel, Stage::AppendWrite), at(rel, Stage::AppendSync)]
            );
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"onetwo");
        let again = handle.append(b"three");
        assert!(matches!(again, Outcome::NotDone(_)), "{again:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"onetwo");
    }

    /// The handle counts every byte it wrote: after a creation and three
    /// appends, the file's length.
    #[test]
    fn the_handle_counts_every_byte_it_wrote() {
        let (dir, store) = store();
        let rel = "a/b.journal";
        let mut handle = done(store.create_exclusive(rel, b"first"));
        for bytes in [&b"a"[..], b"bc", b"def"] {
            done(handle.append(bytes));
        }
        assert_eq!(handle.written(), 11);
        assert_eq!(
            std::fs::metadata(dir.path().join("records").join(rel))
                .unwrap()
                .len(),
            handle.written()
        );
    }

    /// A removal whose unlink fails, the entry still at the name, is not
    /// done; one whose directory sync fails after the unlink is unknown.
    #[test]
    fn a_removal_is_not_done_when_its_unlink_fails_and_unknown_when_its_sync_does() {
        let (dir, store) = store();
        let rel = "a/b.journal";
        let path = dir.path().join("records").join(rel);
        write(&store, rel, b"x");
        {
            let (seen, _watching) = watch(&store, fail_at(rel, Stage::Unlink));
            let removed = store.remove_reported(rel);
            assert!(matches!(removed, Outcome::NotDone(_)), "{removed:?}");
            assert_eq!(seen.take(), vec![at(rel, Stage::Unlink)]);
        }
        assert!(path.exists());
        let (seen, _watching) = watch(&store, fail_at("a", Stage::UnlinkDirSync));
        let removed = store.remove_reported(rel);
        assert!(matches!(removed, Outcome::Unknown(_)), "{removed:?}");
        assert_eq!(
            seen.take(),
            vec![at(rel, Stage::Unlink), at("a", Stage::UnlinkDirSync)]
        );
        assert!(!path.exists());
    }

    // The store's directory is read only to plant a symlink, which needs a
    // unix host.
    #[cfg_attr(not(unix), allow(unused_variables))]
    #[test]
    fn list_finds_records_at_any_depth_and_only_regular_files() {
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        write(&store, "v1/documents/notes/deep/b.md.json", b"{}");
        write(&store, "v1/scenes/c.excalidraw.json", b"{}");
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.path().join("records/v1/documents/a.md.json"),
            dir.path().join("records/v1/documents/link.md.json"),
        )
        .unwrap();

        let listing = store.list("v1/documents").unwrap();
        assert_eq!(
            sorted(listing.records),
            vec![
                "v1/documents/a.md.json".to_string(),
                "v1/documents/notes/deep/b.md.json".to_string(),
            ]
        );
        assert!(listing.unreadable.is_empty());
        assert!(store.list("v1/missing").unwrap().records.is_empty());
        assert!(store.list("v1/documents/a.md.json").is_err());
    }

    /// A directory of the store that cannot be listed, or whose entries
    /// cannot be looked at, costs its own records alone: every other record
    /// is still listed, and the listing names what it could not read.
    #[cfg(unix)]
    #[test]
    fn list_skips_what_it_cannot_read_and_lists_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        write(&store, "v1/documents/locked/b.md.json", b"{}");
        write(&store, "v1/documents/unsearchable/c.md.json", b"{}");
        write(&store, "v1/documents/z/d.md.json", b"{}");
        let records = dir.path().join("records/v1/documents");
        let mode = |name: &str, mode| {
            std::fs::set_permissions(records.join(name), std::fs::Permissions::from_mode(mode))
                .unwrap()
        };
        // Not listable, and listable but its entries cannot be looked at.
        mode("locked", 0o000);
        mode("unsearchable", 0o400);
        let privileged = std::fs::read_dir(records.join("locked")).is_ok();
        let listed = store.list("v1/documents");
        mode("locked", 0o700);
        mode("unsearchable", 0o700);
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        let listed = listed.expect("a listing despite the unreadable directories");
        assert_eq!(
            sorted(listed.records),
            vec![
                "v1/documents/a.md.json".to_string(),
                "v1/documents/z/d.md.json".to_string(),
            ]
        );
        // The directory that cannot be searched is named whole, or by the
        // entry in it that cannot be looked at, as the platform's listing
        // fails.
        let unreadable = sorted(listed.unreadable);
        assert!(
            matches!(
                unreadable.as_slice(),
                [locked, unsearchable] if locked == "v1/documents/locked/"
                    && unsearchable.starts_with("v1/documents/unsearchable")
            ),
            "{unreadable:?}"
        );
    }

    /// An entry a listing of a directory of the store skipped because it
    /// could not be read (an entry error, or a type that could not be read,
    /// here injected) may be a record: the listing names that directory as
    /// unreadable and lists the rest. A listing that reads every entry names
    /// nothing.
    #[test]
    fn list_names_a_directory_whose_entries_it_could_not_read() {
        use crate::rooted_fs::list_entry_faults::{fail, Fault};
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        write(&store, "v1/documents/sub/b.md.json", b"{}");
        let whole = store.list("v1/documents").unwrap();
        assert_eq!(
            (sorted(whole.records), whole.unreadable),
            (
                vec![
                    "v1/documents/a.md.json".to_string(),
                    "v1/documents/sub/b.md.json".to_string(),
                ],
                Vec::<String>::new()
            )
        );
        for fault in [Fault::Entry, Fault::Type] {
            let _fault = fail(&dir.path().join("records/v1/documents/sub"), fault);
            let partial = store.list("v1/documents").unwrap();
            assert_eq!(
                (sorted(partial.records), partial.unreadable),
                (
                    vec!["v1/documents/a.md.json".to_string()],
                    vec!["v1/documents/sub/".to_string()]
                ),
                "{fault:?}"
            );
        }
    }

    /// A record moves to a free name, its new directory made; a name that
    /// is taken is refused and both records stay as they were, and so is a
    /// move of what is not a record.
    #[test]
    fn move_record_takes_only_a_free_name() {
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"first");
        store
            .move_record("v1/documents/a.md.json", "aside/documents/a.md.json")
            .unwrap();
        let records = dir.path().join("records");
        assert!(!records.join("v1/documents/a.md.json").exists());
        assert_eq!(
            std::fs::read(records.join("aside/documents/a.md.json")).unwrap(),
            b"first"
        );
        write(&store, "v1/documents/a.md.json", b"second");
        assert!(matches!(
            store.move_record("v1/documents/a.md.json", "aside/documents/a.md.json"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        assert_eq!(
            std::fs::read(records.join("v1/documents/a.md.json")).unwrap(),
            b"second"
        );
        assert_eq!(
            std::fs::read(records.join("aside/documents/a.md.json")).unwrap(),
            b"first"
        );
        assert!(store.move_record("v1/documents", "aside/v1").is_err());
        assert!(records.join("v1/documents").is_dir());
    }

    /// Opening a store to read it creates nothing where there is none.
    #[test]
    fn open_existing_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SidecarStore::open_existing(dir.path().join("records"))
            .unwrap()
            .is_none());
        assert!(!dir.path().join("records").exists());
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        let opened = SidecarStore::open_existing(dir.path().join("records"))
            .unwrap()
            .expect("the store");
        assert_eq!(
            opened.list("v1").unwrap().records,
            vec!["v1/documents/a.md.json".to_string()]
        );
    }

    #[test]
    fn remove_deletes_a_record_and_a_missing_one_is_removed_already() {
        let (_dir, store) = store();
        write(&store, "v1/documents/notes/a.md.json", b"{}");
        store.remove("v1/documents/notes/a.md.json").unwrap();
        assert!(matches!(
            store.classify("v1/documents/notes/a.md.json").unwrap(),
            WorkspacePath::Missing
        ));
        store.remove("v1/documents/notes/a.md.json").unwrap();
        assert!(store.list("v1/documents").unwrap().records.is_empty());
    }

    #[test]
    fn remove_refuses_what_is_not_a_record_and_cannot_leave_the_store() {
        let (dir, store) = store();
        write(&store, "v1/documents/notes/a.md.json", b"{}");
        assert!(store.remove("v1/documents/notes").is_err());
        assert!(store.remove("../outside.json").is_err());
        std::fs::write(dir.path().join("outside.json"), b"keep").unwrap();
        assert!(store.remove("../outside.json").is_err());
        assert_eq!(
            std::fs::read(dir.path().join("outside.json")).unwrap(),
            b"keep"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                dir.path().join("outside.json"),
                dir.path().join("records/v1/link.json"),
            )
            .unwrap();
            assert!(store.remove("v1/link.json").is_err());
            assert_eq!(
                std::fs::read(dir.path().join("outside.json")).unwrap(),
                b"keep"
            );
        }
    }
}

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
//! A layer that must tell another party what reached the disk publishes a
//! record ([`SidecarStore::publish_record`]), and creates, appends to,
//! removes and sets aside a file, through the store's durable operations,
//! each of which answers an [`Outcome`], and reads one back with
//! [`SidecarStore::read_strict`]. A file is set aside by a verified copy
//! that leaves its source ([`SidecarStore::copy_aside`]), whose answer
//! ([`CopyAside`]) also tells a source found absent, which needs no copy,
//! from every failure. Each reaches its file's directory by a walk
//! from the store's root that follows no link, one directory at a time, and
//! a creation makes the directories it needs one at a time, syncing each in
//! its parent.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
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

/// What a copy aside ([`SidecarStore::copy_aside`]) is known to have done:
/// the outcomes of every durable operation, and one answer of its own, that
/// its source is absent. Only that answer says a source needs no copy; an
/// error of any kind, a not-found one included, never does.
#[must_use = "a copy's answer says whether its source is preserved"]
#[derive(Debug)]
pub enum CopyAside {
    /// The verified copy is made, at the store-relative name answered.
    Done(String),
    /// The copy looked at its source's own name, under the directories its
    /// walk opened, and nothing was there or the file system refuses the
    /// name as too long, or a directory on the way to it is absent: there
    /// is nothing to preserve, and nothing was made.
    SourceAbsent,
    /// It is known that nothing of the copy reached the store, and its
    /// source was not found absent: the source is not preserved.
    NotDone(ChanError),
    /// Anything else: the copy may have reached the store, and nothing of
    /// it is proven.
    Unknown(ChanError),
}

impl From<Outcome<String>> for CopyAside {
    fn from(outcome: Outcome<String>) -> Self {
        match outcome {
            Outcome::Done(copy) => Self::Done(copy),
            Outcome::NotDone(error) => Self::NotDone(error),
            Outcome::Unknown(error) => Self::Unknown(error),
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
/// them. A copy whose numbered name is too long for the file system is set
/// aside in a numbered directory of its kind there, `unusable/documents~N`
/// ([`in_set_aside`]).
pub const RECOVERY_SET_ASIDE: &str = "unusable";

/// The kind and number a directory of a kind under [`RECOVERY_SET_ASIDE`]
/// names: `("documents", 1)` for `documents`, and `("documents", N)` for
/// `documents~N`, spelled as a copy's other name spells it
/// ([`SidecarStore::copy_aside`]): decimal digits with no leading zero, 2
/// or more.
fn numbered_kind(component: &str) -> Option<(&str, u64)> {
    let Some((kind, digits)) = component.split_once('~') else {
        return Some((component, 1));
    };
    if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let n = digits.parse().ok().filter(|n: &u64| *n >= 2)?;
    Some((kind, n))
}

/// The store-relative `file` under [`RECOVERY_SET_ASIDE`] as a set-aside
/// file: its kind's directory, the path under that kind's directory, and
/// the directory's number. `("documents", "a.md.json", 1)` for
/// `unusable/documents/a.md.json`, and `("documents", "a.md.json", 2)` for
/// `unusable/documents~2/a.md.json`: a copy set aside under
/// `unusable/<kind>~N`, which takes that name where `~N` after its leaf
/// would be too long for the file system, is of the same document as the
/// same path under `unusable/<kind>`. A directory named with its trailing
/// `/` has an empty path. It does not check that `<kind>` is a kind the
/// store sets aside: `unusable/foo~2/x` answers `("foo", "x", 2)`, and a
/// file directly in `unusable/` answers its own name as the kind with an
/// empty path, so a caller compares the kind with its own. `None` for a
/// file outside `unusable/`, for `unusable/` itself, and for a numbered
/// name spelled otherwise than a copy spells it.
pub fn in_set_aside(file: &str) -> Option<(&str, &str, u64)> {
    let rest = file.strip_prefix(RECOVERY_SET_ASIDE)?.strip_prefix('/')?;
    let (component, under) = rest.split_once('/').unwrap_or((rest, ""));
    let (kind, n) = numbered_kind(component)?;
    (!kind.is_empty()).then_some((kind, under, n))
}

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
///
/// A document's journal (`<path>.journal`) has meaning only beside its
/// record (`<path>.json`). Under [`RECOVERY_RECORDS`], a journal beside its
/// record is listed with it and holds nothing back on its own; a journal
/// with no record beside it is read, under the journal's bound, and holds
/// nothing back when its frames are whole or end torn
/// ([`journal_frames::walk`](crate::journal_frames::walk)), since nothing
/// will read it; one with damaged framing, over the bound, or that cannot be
/// read may be an artifact a person wants, and is listed. Only a regular
/// file is a journal, as only one is a record: a directory, a link or a
/// special file at a journal's name is skipped and holds nothing back. Under
/// [`RECOVERY_SET_ASIDE`] every file is listed, a numbered directory of a
/// kind's included, since each has to be removed by hand. The text of the
/// error names each document once for its live files and once for its
/// set-aside ones ([`group_held_files`]).
///
/// A move that is not done holds a wipe back too
/// ([`MoveStore`](crate::MoveStore)): the record of each open move under
/// `moves/`, each held envelope under `moves-held/` and every entry parked
/// under `moves-tmp/` are listed. A malformed record or a directory that
/// cannot be listed whole is named as unreadable. A done move's record
/// holds nothing back, nor does an atomic writer's temporary in either
/// record directory.
pub fn refuse_over_unsaved_text(dir: &Path, drafts: Option<&Path>) -> Result<()> {
    let mut records = Vec::new();
    let mut unreadable = Vec::new();
    match SidecarStore::open_existing(dir.to_path_buf()) {
        Ok(None) => {}
        Ok(Some(store)) => {
            for held in [RECOVERY_RECORDS, RECOVERY_SET_ASIDE] {
                match store.list(held) {
                    Ok(listing) if held == RECOVERY_RECORDS => {
                        records.extend(store.held_in_use(&listing.records));
                        unreadable.extend(listing.unreadable);
                    }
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
            let (moves, unread) = crate::move_intent::unresolved_in(&store);
            records.extend(moves);
            unreadable.extend(unread);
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

/// The directory, under [`RECOVERY_RECORDS`] and [`RECOVERY_SET_ASIDE`], of
/// the documents' files: a record `<path>.json` and a journal
/// `<path>.journal`, each set aside with `~N` after it where an earlier one
/// holds its name.
const DOCUMENTS: &str = "documents";

/// The files of one document, or one other file, among those a wipe's guard
/// holds back ([`group_held_files`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldGroup {
    /// The file the group is named by: its first file.
    pub name: String,
    /// Every file of the group, store-relative: a document's records, then
    /// its journals, each with no number first and then by its number
    /// (`~N`, or the numbered set-aside directory it is in).
    pub files: Vec<String>,
}

/// Which file of a document a store file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DocumentFile {
    Record,
    Journal,
}

/// The store-relative `files` by document, sorted by name: a document's
/// record and journal that spell the same path under `documents/`, either
/// live or set aside (`<path>.json`, `<path>.json~N`, `<path>.journal`,
/// `<path>.journal~N`, and the same names under a numbered documents
/// directory, `documents~N/`, numbered N: [`in_set_aside`]), are one group
/// with all its files, named by its record where it has one. Every other file, a
/// drawing's record included, is a group of its own.
pub fn group_held_files(files: &[String]) -> Vec<HeldGroup> {
    type Parts<'a> = Vec<(DocumentFile, u64, &'a str)>;
    let mut documents: std::collections::BTreeMap<(&str, &str), Parts<'_>> =
        std::collections::BTreeMap::new();
    let mut groups = Vec::new();
    for file in files {
        match document_file(file) {
            Some((top, path, which, number)) => {
                documents
                    .entry((top, path))
                    .or_default()
                    .push((which, number, file.as_str()));
            }
            None => groups.push(HeldGroup {
                name: file.clone(),
                files: vec![file.clone()],
            }),
        }
    }
    for mut parts in documents.into_values() {
        parts.sort_unstable();
        let files: Vec<String> = parts
            .into_iter()
            .map(|(_, _, file)| file.to_string())
            .collect();
        if let Some(name) = files.first().cloned() {
            groups.push(HeldGroup { name, files });
        }
    }
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    groups
}

/// The store-relative `file` as a document's file: whether it is live
/// ([`RECOVERY_RECORDS`]) or set aside ([`RECOVERY_SET_ASIDE`]), the path its
/// name spells under its documents directory (the name before `.json` or
/// `.journal`), which file it is, and its number: N for a name with `~N`,
/// the directory's number for one in a numbered documents directory set
/// aside ([`in_set_aside`]), 1 for any other. `None` for a file outside a
/// documents directory or of another name.
fn document_file(file: &str) -> Option<(&'static str, &str, DocumentFile, u64)> {
    let (top, path, directory) = match in_set_aside(file) {
        Some((DOCUMENTS, path, n)) => (RECOVERY_SET_ASIDE, path, n),
        Some(_) => return None,
        None => (
            RECOVERY_RECORDS,
            file.strip_prefix(RECOVERY_RECORDS)?
                .strip_prefix('/')?
                .strip_prefix(DOCUMENTS)?
                .strip_prefix('/')?,
            1,
        ),
    };
    let (name, number) = match path.rsplit_once('~') {
        Some((name, n)) if !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()) => {
            (name, n.parse().ok()?)
        }
        _ => (path, directory),
    };
    if let Some(path) = name.strip_suffix(".json") {
        return Some((top, path, DocumentFile::Record, number));
    }
    name.strip_suffix(".journal")
        .map(|path| (top, path, DocumentFile::Journal, number))
}

/// The record beside the live journal `file`: `v1/documents/<path>.json`
/// for `v1/documents/<path>.journal`. `None` for any other file.
fn record_beside(file: &str) -> Option<String> {
    file.strip_prefix(RECOVERY_RECORDS)?
        .strip_prefix('/')?
        .strip_prefix(DOCUMENTS)?
        .strip_prefix('/')?;
    let path = file.strip_suffix(".journal")?;
    Some(format!("{path}.json"))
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
    /// has anchored, each with the directory it anchored there (device and
    /// inode, or volume and file index): it synced the directory's parent
    /// with success after it found or made that directory there, and that
    /// parent is anchored or is the store's root, so the directory's entry
    /// survives a crash (on Unix; off Unix a directory sync is no call and
    /// nothing is claimed).
    ///
    /// The memory is sound for the store alone, which is its only writer: the
    /// store removes files, and a directory only as part of a tree of empty
    /// directories at the name a move's entry is renamed onto, after which
    /// it forgets every directory anchored at that name or under it; its
    /// rename of an entry forgets every directory anchored at either name
    /// of the rename or under it; and its tree is removed only as a whole,
    /// under the workspace lock, so a directory it anchored keeps its entry
    /// for as long as the store remembers it. Another program can
    /// still move one away and put another at its name: a walk counts a
    /// directory anchored only while its name holds the very directory
    /// remembered, so it syncs one made or put there in its parent whatever
    /// the path, and replaces the stale entry once that sync succeeds.
    anchored: Mutex<HashMap<String, file_identity::NodeId>>,
    /// Every copy this store made that was `Done`
    /// ([`copy_aside`](Self::copy_aside)), for its own life: the only
    /// proof that a file at a live name is preserved. A file found at a
    /// copy's name by anyone else proves nothing, since its bytes may be in
    /// the page cache alone.
    copies: Mutex<Vec<Copied>>,
}

/// How deep below its top a tree of empty directories at a move's
/// destination may go for the store to remove it
/// ([`SidecarStore::prune_empty_tree`]).
const PRUNE_DEPTH: usize = 128;

/// How many directories, its top included, a tree of empty directories at
/// a move's destination may hold for the store to remove it
/// ([`SidecarStore::prune_empty_tree`]).
const PRUNE_DIRS: usize = 4_096;

/// What one component of a walk found at its name, looked at without
/// following it.
enum Step {
    /// No entry has the name.
    Absent,
    /// An entry that is not a directory, a symbolic link included, of the
    /// kind named: refused, never followed.
    NotDir(&'static str),
    /// The directory, opened without following a link and checked to be the
    /// directory the look saw, which it is.
    Dir(Dir, file_identity::NodeId),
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

/// Where an entry of the store is, as its directory's listing and a look
/// at its name that follows no link tell it ([`SidecarStore::spelled`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spelled {
    /// No entry has the name: the look finds nothing, or a directory on the
    /// way is absent.
    Absent,
    /// The directory's listing holds the name byte for byte, and the look
    /// at it finds the entry numbered `number`, of the kind `kind`.
    Listed {
        number: file_identity::FileNumber,
        kind: file_identity::EntryKind3,
    },
    /// The listing does not hold the name while the look at it finds the
    /// entry numbered `number`: the volume answers this spelling with
    /// another spelling's entry.
    Folded { number: file_identity::FileNumber },
}

/// The kinds of entry a caller of [`SidecarStore::relocate`] moves between
/// its names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relocated {
    /// A directory alone: an entry of any other kind at one of the names
    /// is no entry of the caller's.
    Directory,
    /// A directory, or a regular file where `from` and `to` are names in
    /// one directory and the `tmp` given, if any, is a name in `moves-tmp`.
    DirectoryOrFile,
}

/// What a barrier's look at one name found
/// ([`SidecarStore::reprove_placed`]): the deepest directory on its way
/// that opened, by its store-relative path, whether that directory is the
/// name's own, and what the name holds there.
struct Placed {
    dir: Arc<Dir>,
    dir_rel: String,
    whole: bool,
    spelled: Spelled,
}

/// Every name of the store's directory `folder`, at the store-relative
/// `rel`, of any kind, in no order. The listing is whole or it is the
/// error: an entry that cannot be read, and more entries than the
/// one-level listing cap, never answer a short list.
fn entry_names(folder: &Dir, rel: &str) -> Result<Vec<OsString>> {
    let failed = |error: io::Error| {
        ChanError::io_with_context(error, format!("listing the store directory {rel}"))
    };
    let mut names = Vec::new();
    for entry in folder.entries().map_err(failed)? {
        if names.len() >= fs_ops::LIST_DIR_LIMIT {
            return Err(ChanError::Io(format!(
                "listing the store directory {rel}: it holds more than {} entries",
                fs_ops::LIST_DIR_LIMIT
            )));
        }
        let entry = entry.map_err(failed)?;
        names.push(entry.file_name());
    }
    Ok(names)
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
        .map(|dir| Step::Dir(dir, node))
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

/// Whether a look at a file's own name that failed with `error` found that
/// the name holds no file: nothing has it, or the file system refuses it as
/// a name (`ErrorKind::InvalidFilename`, as a name longer than it takes),
/// and a name it refuses holds no file and can hold none. Only a file's own
/// name is judged so; a directory on the way whose name is refused is an
/// error, as is every other failure of a look.
fn holds_no_file(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename
    )
}

/// The failure of an operation on the store-relative file `rel` whose
/// directory, opened by its walk, is no longer at its name once the file is
/// made there: the file is at no name the store knows.
fn moved_away(rel: &str) -> ChanError {
    ChanError::Io(format!(
        "the directory of sidecar record {rel} is no longer at its name"
    ))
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
    /// is, under a directory that was opened, or the file system refuses the
    /// name itself as too long, which holds no file.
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
/// nothing else. Dropping it closes the file. Its appends reach the file
/// the handle holds: a file another program puts at its name is not seen,
/// and an append's outcome says nothing of what the name holds.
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

/// Open the regular file `leaf` names in `parent` to read it, as the strict
/// read opens one: the name looked at without following it, then opened
/// without following a link and without blocking on a special file, and the
/// handle checked to be a regular file. `Ok(None)` is a name the look or
/// the open found holding no file ([`holds_no_file`]); anything else at it
/// is `ChanError::SpecialFile`, left where it is.
fn open_regular(parent: &Dir, leaf: &OsStr, rel: &str) -> Result<Option<cap_std::fs::File>> {
    let special = |kind: &str| ChanError::SpecialFile {
        kind: kind.to_string(),
        path: PathBuf::from(rel),
    };
    let failed = |error: io::Error| {
        ChanError::io_with_context(error, format!("opening sidecar record {rel}"))
    };
    match parent.symlink_metadata(leaf) {
        Ok(looked) if looked.is_file() && !looked.file_type().is_symlink() => {}
        Ok(looked) => return Err(special(describe_cap_file_kind(&looked.file_type()))),
        Err(error) if holds_no_file(&error) => return Ok(None),
        Err(error) => return Err(failed(error)),
    }
    let file = match open_to_read(parent, leaf) {
        Ok(Some(file)) => file,
        Ok(None) => return Err(special("symlink")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    let opened = file.metadata().map_err(failed)?;
    if !opened.is_file() || opened.file_type().is_symlink() {
        return Err(special(describe_cap_file_kind(&opened.file_type())));
    }
    Ok(Some(file))
}

/// The bytes a copy reads, hashes and writes at a time.
const COPY_CHUNK: usize = 64 * 1024;

/// How many names a copy tries, `to` and then its second up to its Nth
/// ([`SidecarStore::copy_aside`]), before it refuses, so a file system that
/// answers every create with "exists" cannot hold the call.
const COPY_NAMES_MAX: u32 = 10_000;

/// How many records a proof ([`SidecarStore::reprove_in`]) holds open at a
/// time, beside their directory and the directories above it, so that the
/// descriptors it takes do not grow with what a directory holds.
const PROVE_CHUNK: usize = 32;

/// A record a proof has read and synced ([`SidecarStore::reprove_in`]), by
/// its store-relative path and its name in its directory, with which file
/// it is.
struct Proving<'n> {
    rel: String,
    leaf: &'n OsStr,
    /// The file as it stood when the proof opened it, before a byte of it
    /// was read.
    before: ProvedFile,
    /// The handle the record was read and synced through, open until the
    /// proof's end has looked at the name again: while it is open the
    /// file's number is given to no other file, so the same number at the
    /// name proves the name holds the file that was synced.
    _file: cap_std::fs::File,
}

/// Which file held a record's bytes when a proof or a write of the record
/// ended, and how that file stood: its whole number
/// ([`file_identity::FileNumber`]) and the marks that move when a file is
/// written, renamed or linked, which are its length, its modification time
/// and its change time ([`file_identity::FileId`]). Both are read through
/// one handle of the file, so both are of one file.
///
/// A name holds this very file, unchanged, only where it answers the same
/// number and the same marks, with a change time that could be read
/// ([`still_at`](Self::still_at)). That says less than "the name holds the
/// bytes that were proved, durably" in four ways, none of which is seen:
///
/// - A write that keeps the file's length and falls within the same tick
///   of the file system's clock as the file's last change leaves every
///   mark as it was.
/// - A write through a shared mapping to a page that is already dirty
///   moves no mark until the page is written back.
/// - The marks are of the file alone: a directory on the way to it that
///   was renamed away and back leaves the file, and so the value, as it
///   was, with nothing saying its entry is on stable storage.
/// - A number is one file's only while a handle of that file is open. A
///   value kept past its handle, as a remembered proof is, can meet a new
///   file that was given the freed number and, within the same tick of the
///   clock, the same marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProvedFile {
    number: file_identity::FileNumber,
    stamp: file_identity::FileId,
}

impl ProvedFile {
    /// The file the open handle `file` holds, as it stands now, read from
    /// the handle itself. `Ok(None)` is a handle of anything but a regular
    /// file, and on Windows a file that changed between the two queries
    /// its marks take.
    fn through(file: &cap_std::fs::File) -> io::Result<Option<Self>> {
        let number = file_identity::FileNumber::of_handle(file)?;
        let meta = file.metadata()?;
        Ok(file_identity::file_of_open(file, &meta)?.map(|stamp| Self { number, stamp }))
    }

    /// The file `leaf` names in `folder` now, as it stands: the name is
    /// opened once for its metadata alone, with no link followed, and the
    /// number and the marks are both read from that handle. `Ok(None)` is a
    /// name that holds no regular file.
    fn named(folder: &Dir, leaf: &OsStr) -> io::Result<Option<Self>> {
        let file_identity::EntryAt::File(handle) = file_identity::open_entry_at(folder, leaf)?
        else {
            return Ok(None);
        };
        let number = file_identity::FileNumber::of_handle(&handle)?;
        Ok(file_identity::file_of_handle(&handle)?.map(|stamp| Self { number, stamp }))
    }

    /// Whether `leaf` names in `folder`, now, this very file, standing as
    /// it stood when this value was read: the same whole number, and the
    /// same length, modification time and change time, the change time
    /// readable on both sides. The same number is the same file only while
    /// a handle of the file this value was read through is still open,
    /// which keeps the number from being given to another file. A caller
    /// that holds none, as one that asks for a remembered proof, has the
    /// marks alone to tell a new file of that number apart.
    fn still_at(&self, folder: &Dir, leaf: &OsStr) -> io::Result<bool> {
        Ok(Self::named(folder, leaf)?.is_some_and(|now| {
            self.number == now.number && self.stamp.same_file_unchanged(&now.stamp)
        }))
    }
}

/// Open the record `leaf` names in `folder` as the strict read opens one,
/// take which file it is and how it stands through that handle
/// ([`ProvedFile::through`]), and only then read it, through the same
/// handle: the handle and the file as it stood before the read, where the
/// file holds exactly `bytes`. `Ok(None)` is a name that holds no file, or
/// a file of other bytes; anything but a regular file at the name is
/// `ChanError::SpecialFile`, and a file that answers no whole number, or
/// no change time, is an error: nothing could find it unchanged later.
fn read_marked(
    folder: &Dir,
    leaf: &OsStr,
    rel: &str,
    bytes: &[u8],
) -> Result<Option<(cap_std::fs::File, ProvedFile)>> {
    let failed = |error: io::Error| {
        ChanError::io_with_context(error, format!("reading sidecar record {rel}"))
    };
    let Some(mut file) = open_regular(folder, leaf, rel)? else {
        return Ok(None);
    };
    let Some(before) = ProvedFile::through(&file).map_err(failed)? else {
        return Ok(None);
    };
    // A change time that could not be read compares equal to none, its own
    // included: no later look could find this file unchanged.
    if !before.stamp.same_file_unchanged(&before.stamp) {
        return Err(ChanError::Io(format!(
            "sidecar record {rel} is in a file whose change time cannot be read, so nothing \
             can prove it"
        )));
    }
    // One byte past the bytes expected tells a longer file apart without
    // reading more of it.
    let bound = u64::try_from(bytes.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut read = Vec::new();
    io::Read::read_to_end(&mut io::Read::take(&mut file, bound), &mut read).map_err(failed)?;
    Ok((read == bytes).then_some((file, before)))
}

/// The read-back that ends a write of the record `leaf` names in `folder`,
/// `pin` being the write's own temporary, pinned before it was given the
/// name: the name is read through one handle ([`read_marked`]), which must
/// answer the pin's whole number and hold exactly `bytes`. While the pin
/// lives its file's number is given to no other file, so that number at
/// the name is the temporary the write synced. Answers the file as it
/// stood before its bytes were read back; `Ok(None)` is a name that holds
/// another file, whatever its bytes, or other bytes.
fn read_written(
    folder: &Dir,
    leaf: &OsStr,
    rel: &str,
    bytes: &[u8],
    pin: &file_identity::FilePin,
) -> Result<Option<ProvedFile>> {
    let Some((_file, read)) = read_marked(folder, leaf, rel, bytes)? else {
        return Ok(None);
    };
    Ok((read.number == pin.number()).then_some(read))
}

/// Sync the file a proof read through `file`, its read handle. On Unix a
/// file is synced through any descriptor of it.
#[cfg(unix)]
fn sync_through(file: &cap_std::fs::File) -> io::Result<()> {
    file.sync_all()
}

/// Off Unix a handle opened to read cannot flush its file, so a proof syncs
/// nothing through it.
#[cfg(not(unix))]
fn sync_through(file: &cap_std::fs::File) -> io::Result<()> {
    let _ = file;
    Ok(())
}

/// What a stat of an open file says moves when the file is written: its
/// length, its modification time and its change time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Marks {
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

/// The [`Marks`] of the open file `file`, read through the handle itself
/// (`fstat`), the times with their nanoseconds.
#[cfg(unix)]
fn marks_of(file: &cap_std::fs::File) -> io::Result<Marks> {
    use cap_std::fs::MetadataExt as _;
    let meta = file.metadata()?;
    Ok(Marks {
        len: meta.len(),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

/// The [`Marks`] of the open file `file`, read through the handle itself:
/// its size, and the last write and change times of its basic information,
/// in 100 ns ticks.
#[cfg(windows)]
fn marks_of(file: &cap_std::fs::File) -> io::Result<Marks> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };
    let len = file.metadata()?.len();
    let size = u32::try_from(std::mem::size_of::<FILE_BASIC_INFO>()).map_err(io::Error::other)?;
    // SAFETY: an all-zero `FILE_BASIC_INFO` is a valid value of the
    // plain-data struct the call fills.
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `file`, and `info` is
    // writable for `size` bytes, the size of the class asked for.
    let filled = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            std::ptr::from_mut(&mut info).cast(),
            size,
        )
    };
    if filled == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Marks {
        len,
        modified: (info.LastWriteTime, 0),
        changed: (info.ChangeTime, 0),
    })
}

/// Any other target reads no change time, so no copy can tell its source
/// was not written while it was read.
#[cfg(not(any(unix, windows)))]
fn marks_of(file: &cap_std::fs::File) -> io::Result<Marks> {
    let _ = file;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform reads no change time of a file",
    ))
}

/// A run of bytes as a copy knows it: how many, and their SHA-256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Content {
    len: u64,
    sha256: [u8; 32],
}

/// Read `file` from where it is to its end through `buf`, handing each chunk
/// to `each` before the next read, and answer what was read.
fn stream_hashed(
    file: &mut impl io::Read,
    buf: &mut [u8],
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Content> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    let mut len = 0u64;
    loop {
        let read = match file.read(buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = &buf[..read];
        hasher.update(chunk);
        len = len.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        each(chunk)?;
    }
    Ok(Content {
        len,
        sha256: hasher.finalize().into(),
    })
}

/// A copy a store made that was `Done`: of which file, at which name, of
/// what bytes, and the copy as a look at its name saw it when its read-back
/// ended.
#[derive(Clone, Debug)]
struct Copied {
    from: String,
    to: String,
    content: Content,
    file: file_identity::FileId,
}

/// The file a copy reads: its store-relative name, its handle and the
/// handle's stat as the copy began.
struct Source<'a> {
    rel: &'a str,
    file: cap_std::fs::File,
    first: Marks,
}

/// Where a copy's exclusive create made its file
/// ([`SidecarStore::create_free`]): the directory's handle and the
/// store-relative names of the directories on the way to it, the file's
/// store-relative name, its leaf, and its handle.
struct Free {
    parent: Arc<Dir>,
    dirs: Vec<OsString>,
    rel: String,
    name: OsString,
    file: std::fs::File,
}

/// The directories of a copy's Nth name where `~N` after its leaf is too
/// long for the file system: `dirs` with `~N` after the second of them, the
/// kind's directory, so `unusable/documents` becomes `unusable/documents~2`
/// and the leaf, which is the source's own and so a name the file system
/// holds, is unchanged. A kind's directory with `~N` is no kind and holds
/// no record, journal or document's copy of its own name, and a listing of
/// a set-aside file tells its document by the path under the first two
/// directories, as for one under `unusable/documents` ([`in_set_aside`]).
/// `None` where `dirs` has fewer than two.
fn numbered_kind_dirs(dirs: &[&OsStr], n: u32) -> Option<Vec<OsString>> {
    let (first, rest) = dirs.split_first()?;
    let (kind, rest) = rest.split_first()?;
    let mut numbered = kind.to_os_string();
    numbered.push(format!("~{n}"));
    Some(
        [first.to_os_string(), numbered]
            .into_iter()
            .chain(rest.iter().map(|dir| dir.to_os_string()))
            .collect(),
    )
}

/// The file a copy created: its directory, its store-relative name, its leaf
/// and the node its handle created.
struct Made {
    parent: Arc<Dir>,
    rel: String,
    name: OsString,
    node: file_identity::NodeId,
}

impl Made {
    /// Remove the file after an attempt that failed, but only while its name
    /// still holds the node the attempt created, so another writer's file
    /// put there is never removed. The removal is not synced: after a crash
    /// the file may be back, as after a kill, and a file this cannot remove
    /// stays; either is listed like every file of its directory.
    fn discard(&self) {
        match file_identity::file_at(&self.parent, &self.name) {
            Ok(Some(now)) if now.node() == self.node => {
                if let Err(error) = self.parent.remove_file(&self.name) {
                    tracing::warn!(copy = self.rel, %error, "the file of a failed copy cannot be removed");
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                tracing::warn!(
                    copy = self.rel,
                    "the name of a failed copy holds another file, left"
                );
            }
            Err(error) => {
                tracing::warn!(copy = self.rel, %error, "the file of a failed copy cannot be looked at, left");
            }
        }
    }
}

/// Read the copy `made` back through a new open of its name, as the strict
/// read opens one: it must be the file the copy created, hold `content`, and
/// be at its name, unchanged, from before the read to its end. Answers the
/// copy as the last look saw it.
fn read_back(made: &Made, content: Content, buf: &mut [u8]) -> Result<file_identity::FileId> {
    let rel = made.rel.as_str();
    let failed = |error: io::Error| {
        ChanError::io_with_context(error, format!("reading back the copy {rel}"))
    };
    let other = || ChanError::Io(format!("the name of the copy {rel} holds another file"));
    let mut file = open_regular(&made.parent, &made.name, rel)?
        .ok_or_else(|| ChanError::Io(format!("the copy {rel} is gone from its name")))?;
    if file_identity::node_of(&file).map_err(failed)? != made.node {
        return Err(other());
    }
    let look = || match file_identity::file_at(&made.parent, &made.name) {
        Ok(Some(now)) if now.node() == made.node => Ok(now),
        Ok(_) => Err(other()),
        Err(error) => Err(failed(error)),
    };
    let before = look()?;
    let read = stream_hashed(&mut file, buf, |_| Ok(())).map_err(failed)?;
    if read != content {
        return Err(ChanError::Io(format!(
            "the copy {rel} does not hold the bytes copied"
        )));
    }
    let after = look()?;
    if after != before {
        return Err(ChanError::Io(format!(
            "the copy {rel} changed while it was read back"
        )));
    }
    Ok(after)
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

/// Keep the parent until its last child is visited. Opening the children
/// eagerly would need one descriptor per sibling in a wide store.
struct PendingDir {
    parent: Arc<Dir>,
    name: String,
    rel: String,
}

impl SidecarStore {
    /// Open the store at `dir`, creating the directory when it is absent,
    /// and prove its root's place before anything under it is claimed
    /// anchored: from the root's own handle the directories above it are
    /// opened one by one up to the one whose device and inode are those of
    /// the directory `top` names ([`fs_ops::climb`]), and each is synced,
    /// nearest first, `top` last. This is done on every open, since nothing
    /// tells a store that whoever made those directories synced them.
    ///
    /// A climb that does not meet `top`, because a link puts the store in
    /// another tree or `top` cannot be looked at, ends at the top of the
    /// whole directory tree or at a parent it cannot open, and the open goes
    /// on with every directory it reached synced. A sync that fails fails
    /// the open. Off Unix no climb is made and nothing is synced.
    pub(crate) fn open(dir: PathBuf, top: &Path, transfer_max_bytes: u64) -> Result<Self> {
        std::fs::create_dir_all(&dir).map_err(|error| {
            ChanError::io_with_context(error, format!("creating {}", dir.display()))
        })?;
        let store = Self {
            fs: RootedFs::open(dir, transfer_max_bytes)?,
            anchored: Mutex::default(),
            copies: Mutex::default(),
        };
        store.sync_above_root(top)?;
        Ok(store)
    }

    /// Sync every directory above the store's root up to and with the one
    /// `top` names, as [`open`](Self::open) does.
    #[cfg(unix)]
    fn sync_above_root(&self, top: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let met = match std::fs::metadata(top) {
            Ok(meta) => Some(fs_ops::ClimbTop {
                dev: meta.dev(),
                ino: meta.ino(),
            }),
            Err(error) => {
                tracing::warn!(top = %top.display(), %error, "the top of a sidecar store cannot be looked at");
                None
            }
        };
        let climb = fs_ops::climb(&self.fs.dir(), met);
        match &climb.end {
            fs_ops::ClimbEnd::Met => {}
            fs_ops::ClimbEnd::TreeTop => {
                tracing::debug!(root = %self.root().display(), top = %top.display(), "a sidecar store is not under its top");
            }
            fs_ops::ClimbEnd::Failed(error) => {
                tracing::warn!(root = %self.root().display(), %error, "a parent of a sidecar store cannot be opened");
            }
        }
        for dir in &climb.dirs {
            fs_ops::sync_dir_observed(dir).map_err(|error| {
                ChanError::Io(format!(
                    "syncing a directory above the store {}: {error}",
                    self.root().display()
                ))
            })?;
        }
        Ok(())
    }

    /// Off Unix a directory sync is no call, so nothing above the root is
    /// opened or synced.
    #[cfg(not(unix))]
    fn sync_above_root(&self, top: &Path) -> Result<()> {
        let _ = top;
        Ok(())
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
            copies: Mutex::default(),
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
                Step::Dir(dir, _) => parent = Arc::new(dir),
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
    /// found and is the very directory anchored at its path already, and one
    /// the walk made is synced whatever the anchored set says. A component
    /// enters the set, with its identity, only after its parent's sync
    /// returned success. Answers the directory and its store-relative path;
    /// an error leaves nothing at a file's name.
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
            let (dir, node) = match found {
                Step::Dir(dir, node) => (dir, node),
                Step::NotDir(kind) => return Err(not_a_directory(kind, &rel)),
                Step::Absent => {
                    return Err(ChanError::Io(format!(
                        "the store directory {rel} went away as it was made"
                    )))
                }
            };
            if made || !self.is_anchored(&rel, node) {
                reach!(self.root(), &at, WalkSync)
                    .map_err(ChanError::from)
                    .and_then(|()| fs_ops::sync_dir_handle(&parent))
                    .map_err(|error| {
                        ChanError::Io(format!("syncing the store directory {at:?}: {error}"))
                    })?;
                self.anchor(rel.clone(), node);
            }
            parent = Arc::new(dir);
            at = rel;
        }
        Ok((parent, at))
    }

    /// Whether the directory `node` is the one the store anchored at `rel`.
    fn is_anchored(&self, rel: &str, node: file_identity::NodeId) -> bool {
        self.anchored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(rel)
            == Some(&node)
    }

    fn anchor(&self, rel: String, node: file_identity::NodeId) {
        self.anchored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(rel, node);
    }

    /// Whether the store-relative `dirs` name now, by the walk that follows
    /// no link, the very directory `dir` is, which a walk opened at that
    /// path: one device and inode, or one volume and file index. Another
    /// directory there, none, or a look that fails is false. A directory
    /// that is no longer at its name is no longer anchored there either: the
    /// next walk finds another one at the path and syncs it. The walk starts
    /// from the store's root handle, which follows the tree it opened
    /// wherever that tree is moved, so the store's root replaced at its path
    /// by another program is not seen.
    fn still_named(&self, dirs: &[&OsStr], dir: &Dir) -> bool {
        match self.walk_existing(dirs) {
            Ok(Reach::Whole { dir: named, .. }) => matches!(
                (file_identity::dir_node(&named), file_identity::dir_node(dir)),
                (Ok(now), Ok(opened)) if now == opened
            ),
            Ok(Reach::Short { .. }) | Err(_) => false,
        }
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

    /// Atomically replace one record from caller-fed chunks, as
    /// [`write_atomic_stream`](Self::write_atomic_stream) does, and answer
    /// what is known of it.
    ///
    /// In this order: the making walk anchors every directory from the
    /// record's own up to the store's root; the record is streamed into a
    /// temporary made in the very directory the walk opened and anchored,
    /// never one opened again by the path, which is synced and renamed over
    /// the name there, only while the path from the store's root still
    /// names that directory; that directory is synced; and the path, walked
    /// again without following a link, must still name it. The directories
    /// above the record's own are proven by the walk, before the temporary
    /// exists.
    ///
    /// `Done`: all of it returned success, so the record is in the
    /// directory the walk anchored, and that directory is at its name as a
    /// walk from the store's root handle finds it.
    /// `NotDone`: the failure came before the rename was issued, a failed
    /// walk, a failed `feed` or a path that no longer names the anchored
    /// directory included, so the name holds what it held. `Unknown`: the
    /// rename was issued and it, or a later stage, failed, or the anchored
    /// directory is no longer at its name, so the name may hold the new
    /// bytes, or the new bytes may be at no name at all.
    pub fn publish_record<F>(&self, rel: &str, kind: AtomicWriteKind, feed: F) -> Outcome<FileStat>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let walked =
            split_leaf(&path).and_then(|(dirs, leaf)| Ok((self.walk_making(&dirs)?.0, dirs, leaf)));
        let (folder, dirs, leaf) = match walked {
            Ok(walked) => walked,
            Err(error) => return Outcome::NotDone(error),
        };
        if let Err(error) = reach!(self.root(), rel, PublishStart) {
            return Outcome::NotDone(ChanError::io_with_context(
                error,
                format!("writing sidecar record {rel}"),
            ));
        }
        if kind == AtomicWriteKind::Text && !fs_ops::is_editable_text(rel) {
            use io::Read as _;
            let mut sample = Vec::with_capacity(fs_ops::TEXT_SNIFF_BYTES);
            let text = open_regular(&folder, leaf, rel).is_ok_and(|file| {
                file.is_some_and(|file| {
                    file.take(fs_ops::TEXT_SNIFF_BYTES as u64)
                        .read_to_end(&mut sample)
                        .is_ok()
                        && fs_ops::looks_like_text(&sample)
                })
            });
            if !text {
                return Outcome::NotDone(ChanError::NotEditableText(rel.to_string()));
            }
        }
        let named = || self.still_named(&dirs, &folder);
        let stat = match self
            .fs
            .write_atomic_stream_into(&folder, named, rel, kind, feed)
        {
            Ok(stat) => stat,
            Err(fs_ops::WriteFailure {
                error,
                published: fs_ops::Published::No,
            }) => return Outcome::NotDone(error),
            Err(fs_ops::WriteFailure {
                error,
                published: fs_ops::Published::Unknown,
            }) => return Outcome::Unknown(error),
        };
        if let Err(error) = reach!(self.root(), rel, PublishEnd) {
            return Outcome::Unknown(ChanError::io_with_context(
                error,
                format!("publishing sidecar record {rel}"),
            ));
        }
        if !self.still_named(&dirs, &folder) {
            return Outcome::Unknown(moved_away(rel));
        }
        Outcome::Done(stat)
    }

    /// Replace a disposable cache beside an already published record. The
    /// caller must be able to recover without it after a crash. No directory
    /// is created and neither the file nor its directory is synced.
    ///
    /// `Done` means the rename succeeded and the directory is still at its
    /// name. `NotDone` leaves the previous cache untouched. On `Unknown` the
    /// caller must recheck the file before accounting for its size.
    pub fn replace_cache(&self, rel: &str, bytes: &[u8]) -> Outcome<()> {
        use io::Write as _;

        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (dirs, leaf) = match split_leaf(&path) {
            Ok(split) => split,
            Err(error) => return Outcome::NotDone(error),
        };
        let limit = self.fs.transfer_max_bytes();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > limit {
            return Outcome::NotDone(ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            });
        }
        let folder = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, .. }) => dir,
            Ok(Reach::Short { .. }) => {
                return Outcome::NotDone(ChanError::NotFound(format!(
                    "missing directory for sidecar cache {rel}"
                )))
            }
            Err(error) => return Outcome::NotDone(error),
        };
        let failed =
            |error| ChanError::io_with_context(error, format!("writing sidecar cache {rel}"));
        let stage = || -> Result<_> {
            let target = self.fs.writable_in(&folder, &path)?;
            let destination = if target.stat.is_some() {
                fs_ops::AtomicWriteDestination::Replace
            } else {
                fs_ops::AtomicWriteDestination::Create
            };
            reach!(self.root(), rel, CacheStart).map_err(failed)?;
            let mut tmp = fs_ops::AtomicWriteTemp::new(&*folder, destination).map_err(failed)?;
            tmp.as_file_mut().write_all(bytes).map_err(failed)?;
            reach!(self.root(), rel, CacheRename).map_err(failed)?;
            if !self.still_named(&dirs, &folder) {
                return Err(moved_away(rel));
            }
            self.fs.writable_in(&folder, &path)?;
            Ok(tmp)
        };
        let tmp = match stage() {
            Ok(tmp) => tmp,
            Err(error) => return Outcome::NotDone(error),
        };
        if let Err(error) =
            fs_ops::publish_cache(tmp, leaf).and_then(|()| reach!(self.root(), rel, CacheEnd))
        {
            return Outcome::Unknown(failed(error));
        }
        if !self.still_named(&dirs, &folder) {
            return Outcome::Unknown(moved_away(rel));
        }
        Outcome::Done(())
    }

    /// Open one regular file for synchronous reads of at most
    /// [`BINARY_STREAM_CHUNK_SIZE`](crate::BINARY_STREAM_CHUNK_SIZE) bytes on
    /// the caller's thread.
    pub fn read_bytes_bounded(&self, rel: &str) -> Result<BoundedFileReader> {
        self.fs.read_bytes_bounded(rel)
    }

    /// Read the whole of one file of the store, at most `max_bytes` of it,
    /// telling apart what is at its name ([`StrictRead`]); every other
    /// failure is the error, never an absence. A file's own name that the
    /// file system refuses as too long (`ErrorKind::InvalidFilename`) holds
    /// no file and is absent; such a name of a directory on the way is the
    /// error.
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
        let looked =
            match reach!(self.root(), rel, ReadLook).and_then(|()| parent.symlink_metadata(leaf)) {
                Ok(looked) => looked,
                Err(error) if holds_no_file(&error) => return Ok(StrictRead::Absent),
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
    /// is not UTF-8 (no record is named so) and a regular file whose name
    /// has the exact shape the atomic writer gives its temporaries
    /// (`.chan-write-`, `new-` or nothing, the process id in lowercase hex,
    /// `-`, sixteen lowercase hex digits).
    /// No record, journal or copy has that shape, since each ends in `.json`
    /// or `.journal`, with at most `~N` after it; a name that merely begins
    /// with the writer's prefix, as a document's may, is listed, and so is
    /// every directory, whatever its name, since the store's writers make
    /// no directory of that shape.
    /// Each directory is held to the facade's one-level listing cap. A
    /// directory under `dir` that cannot be listed, a directory (`dir`
    /// included) whose listing skipped an entry it could not read, and an
    /// entry that cannot be looked at, is logged and named in
    /// [`SidecarListing::unreadable`]: it costs the records under it, never
    /// the rest, and the caller knows the listing may be short.
    pub fn list(&self, dir: &str) -> Result<SidecarListing> {
        let mut listing = SidecarListing::default();
        let path = fs_ops::validate_rel(dir)?;
        let dirs: Vec<_> = path.iter().collect();
        let Reach::Whole { dir, rel } = self.walk_existing(&dirs)? else {
            return Ok(listing);
        };
        let mut pending = Vec::new();
        self.list_into(&dir, &rel, &mut listing, &mut pending)?;
        while let Some(PendingDir { parent, name, rel }) = pending.pop() {
            let result = match step(&parent, OsStr::new(&name)) {
                Ok(Step::Dir(child, _)) => {
                    self.list_into(&Arc::new(child), &rel, &mut listing, &mut pending)
                }
                Ok(Step::Absent | Step::NotDir(_)) => continue,
                Err(error) => Err(ChanError::from(error)),
            };
            if let Err(error) = result {
                tracing::warn!(dir = rel, %error, "skipping a sidecar record directory");
                listing.unreadable.push(format!("{rel}/"));
            }
        }
        Ok(listing)
    }

    /// Every regular file below a sidecar directory that a move must
    /// account for. A missing tree is empty. An incomplete walk, special
    /// file or non-UTF-8 name denies permission to move a whole tree.
    pub fn files_for_move(&self, dir: &str) -> Result<Vec<String>> {
        let mut files = Vec::new();
        let mut pending = vec![dir.to_owned()];
        while let Some(at) = pending.pop() {
            let path = fs_ops::validate_rel(&at)?;
            let dirs = path.iter().collect::<Vec<_>>();
            let Reach::Whole { dir: folder, .. } = self.walk_existing(&dirs)? else {
                if at == dir {
                    return Ok(Vec::new());
                }
                return Err(moved_away(&at));
            };
            for name in entry_names(&folder, &at)? {
                let child = child_rel(&at, &name);
                let Some(leaf) = name.to_str() else {
                    return Err(ChanError::Io(format!(
                        "invalid name in the store directory {at}"
                    )));
                };
                if file_identity::dir_at(&folder, &name)?.is_some() {
                    pending.push(child);
                } else if file_identity::file_at(&folder, &name)?.is_some() {
                    if !fs_ops::is_made_temp_name(leaf) {
                        files.push(child);
                    }
                } else {
                    return Err(ChanError::Io(format!("unexpected store entry {child}")));
                }
            }
        }
        Ok(files)
    }

    /// The name of every entry of the store's one directory `dir`, of any
    /// kind, in no order, a name that is not UTF-8 by its lossy spelling;
    /// `None` where no directory is there. Nothing is looked at beyond the
    /// names, and the listing is whole or it is the error: a directory that
    /// cannot be reached or listed, an entry that cannot be read, and more
    /// entries than the one-level listing cap, never answer a short list.
    pub(crate) fn names_in(&self, dir: &str) -> Result<Option<Vec<String>>> {
        let path = fs_ops::validate_rel(dir)?;
        let dirs: Vec<&OsStr> = path.iter().collect();
        let Reach::Whole { dir: folder, rel } = self.walk_existing(&dirs)? else {
            return Ok(None);
        };
        let names = entry_names(&folder, &rel)?.into_iter();
        Ok(Some(
            names
                .map(|name| name.to_string_lossy().into_owned())
                .collect(),
        ))
    }

    /// The files under [`RECOVERY_RECORDS`] that hold a wipe of the store
    /// back ([`refuse_over_unsaved_text`]), from `files`, the regular files a
    /// listing there found: every one, but a journal with no record beside
    /// it that holds nothing anyone will read
    /// ([`journal_is_void`](Self::journal_is_void)). Like a record's name, a
    /// journal's name that holds anything but a regular file is no journal:
    /// the listing skips it, and it holds nothing back.
    fn held_in_use(&self, files: &[String]) -> Vec<String> {
        let regular: HashSet<&str> = files.iter().map(String::as_str).collect();
        files
            .iter()
            .filter(|file| match record_beside(file) {
                Some(record) if !regular.contains(record.as_str()) => !self.journal_is_void(file),
                _ => true,
            })
            .cloned()
            .collect()
    }

    /// Whether the journal `rel`, a regular file when it was listed, with no
    /// record beside it, holds nothing anyone will read: its frames are
    /// whole or end torn, or by the time it is read its name holds nothing,
    /// or something other than a regular file, which is no journal. A journal
    /// over its bound, with damaged framing, or that cannot be read, may be
    /// an artifact a person wants, and is not void.
    fn journal_is_void(&self, rel: &str) -> bool {
        let bound = u64::try_from(crate::journal_frames::FILE_LIMIT).unwrap_or(u64::MAX);
        match self.read_strict(rel, bound) {
            Ok(StrictRead::Bytes(bytes)) => matches!(
                crate::journal_frames::walk(&bytes).end,
                crate::journal_frames::End::Whole | crate::journal_frames::End::Torn
            ),
            Ok(StrictRead::Absent | StrictRead::NotRegular(_)) => true,
            Ok(StrictRead::OverBound { .. }) => false,
            Err(error) => {
                tracing::warn!(journal = rel, %error, "a journal with no record cannot be read");
                false
            }
        }
    }

    /// The records under `dir`, which must list; what is under it and
    /// cannot be read is named as unreadable.
    fn list_into(
        &self,
        folder: &Arc<Dir>,
        dir: &str,
        listing: &mut SidecarListing,
        pending: &mut Vec<PendingDir>,
    ) -> Result<()> {
        let listed = self.fs.list_counted_keeping_reserved(
            folder,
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
            if entry.is_dir {
                pending.push(PendingDir {
                    parent: Arc::clone(folder),
                    name: entry.name,
                    rel,
                });
                continue;
            }
            match file_identity::file_at(folder, OsStr::new(&entry.name)) {
                Ok(Some(_)) if !fs_ops::is_made_temp_name(&entry.name) => listing.records.push(rel),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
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
    /// (`sync_all`) and then its directory; and the path, walked again
    /// without following a link, must still name the directory the file was
    /// created in.
    ///
    /// `Done`: all of it returned success. `NotDone`: a stage before the
    /// exclusive create, or the create itself, failed. `Unknown`: the create
    /// succeeded and a later stage failed, or the file's directory is no
    /// longer at its name; the file is closed and no handle is answered.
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
        let named = split_leaf(&path).is_ok_and(|(dirs, _)| self.still_named(&dirs, &parent));
        if !named {
            return Outcome::Unknown(moved_away(rel));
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
            // A name the file system refuses holds nothing to remove, and
            // the create answers that refusal itself.
            Err(error) if holds_no_file(&error) => {}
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
    /// `Done`: the unlink succeeded, or the name was already absent, or the
    /// file system refuses it as too long and so it holds nothing, and then
    /// the sync of the name's directory returned success, and the path,
    /// walked again without following a link, still names the directory the
    /// removal looked and unlinked in. A removal always syncs, an absent name
    /// included; where a directory on the way is absent too, it syncs the
    /// deepest one that exists and makes no look after that sync, so a
    /// directory on the way that another program replaces during it, by one
    /// that holds the name, is not seen.
    ///
    /// `NotDone`: nothing was removed. The name holds something other than a
    /// regular file, which is refused and left; the walk refused a component
    /// that is not a directory; or the unlink failed and a look that follows
    /// nothing still finds the entry.
    ///
    /// `Unknown`: anything else, as an unlink that succeeded followed by a
    /// sync that failed, an unlink that failed followed by a look that cannot
    /// say, or a directory the removal worked in that is no longer at its
    /// path, so the directory there now may hold a file at the name.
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
            Ok(Reach::Whole { dir, rel: dir_rel }) => {
                match self.remove_in(&dir, &dir_rel, rel, leaf) {
                    Outcome::Done(()) if !self.still_named(&dirs, &dir) => {
                        Outcome::Unknown(moved_away(rel))
                    }
                    removed => removed,
                }
            }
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
            Err(error) if holds_no_file(&error) => return self.sync_removal(parent, dir_rel),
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

    /// Prove afresh that each of `records`, a file name in the store's one
    /// directory `dir` with the exact bytes its caller read there, is on
    /// stable storage under that name, and answer for each in the sequence
    /// given. It writes nothing.
    ///
    /// The records are taken [`PROVE_CHUNK`] at a time. For one chunk, in
    /// this order: the directory is reached by the walk that follows no
    /// link; each record's name is opened once without following a link, as
    /// a regular file, and which file that is and how it stands are taken
    /// through the handle ([`ProvedFile`]) before a byte is read; the file
    /// is read through that handle and must hold exactly its bytes, and is
    /// synced through the same handle (on Unix; a read handle cannot be
    /// flushed elsewhere); the directory is synced once, then every
    /// directory above it up to the store's root, which must still be the
    /// directories above it afterwards; and for each record the path the
    /// store is registered at must still hold the root this store opened,
    /// the path walked again must find the directory synced, and the
    /// record's name there must hold the very file that was read, standing
    /// as it stood before it was read. So a record written in place after
    /// its read is not proved, nor one in a store whose directory another
    /// program moved aside. Every handle of a chunk is closed before the
    /// next chunk opens one.
    ///
    /// `Done`: every step of the record's chunk succeeded; it carries the
    /// file proved. `NotDone`: the record's directory or name holds
    /// something else than those bytes in a regular file, or the read
    /// failed, as it does where the file answers no whole number or no
    /// change time; nothing is proved and nothing was synced for it.
    /// `Unknown`: a sync or the end's looks failed, the record's own or one
    /// its chunk shares, so the bytes are at the name and nothing says
    /// they would survive a crash. The other chunks keep their own
    /// answers.
    pub(crate) fn reprove_in(
        &self,
        dir: &str,
        records: &[(&str, &[u8])],
    ) -> Vec<Outcome<ProvedFile>> {
        let mut answers = Vec::with_capacity(records.len());
        for chunk in records.chunks(PROVE_CHUNK) {
            answers.extend(self.reprove_chunk(dir, chunk));
        }
        answers
    }

    /// One chunk of [`reprove_in`](Self::reprove_in), every handle it opens
    /// closed when it answers.
    fn reprove_chunk(&self, dir: &str, chunk: &[(&str, &[u8])]) -> Vec<Outcome<ProvedFile>> {
        let refused = |error: &ChanError| -> Vec<Outcome<ProvedFile>> {
            chunk
                .iter()
                .map(|(name, _)| {
                    Outcome::NotDone(ChanError::Io(format!(
                        "proving sidecar record {dir}/{name}: {error}"
                    )))
                })
                .collect()
        };
        let path = match fs_ops::validate_rel(dir) {
            Ok(path) => path,
            Err(error) => return refused(&error),
        };
        let dirs: Vec<&OsStr> = path.iter().collect();
        let (folder, dir_rel) = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, rel }) => (dir, rel),
            Ok(Reach::Short { .. }) => {
                return refused(&ChanError::NotFound(format!("the store directory {dir}")))
            }
            Err(error) => return refused(&error),
        };
        let mut reads = Vec::with_capacity(chunk.len().min(PROVE_CHUNK));
        for (name, bytes) in chunk {
            reads.push(self.prove_read(&folder, &dir_rel, name, bytes));
        }
        let synced = if reads.iter().any(std::result::Result::is_ok) {
            self.prove_dirs(&folder, &dir_rel)
        } else {
            Ok(())
        };
        reads
            .into_iter()
            .map(|read| match (read, &synced) {
                (Err(answer), _) => answer,
                (Ok(proving), Ok(())) => self.prove_end(&dirs, &folder, proving),
                (Ok(proving), Err(error)) => Outcome::Unknown(ChanError::Io(format!(
                    "proving sidecar record {}: {error}",
                    proving.rel
                ))),
            })
            .collect()
    }

    /// A proof's read of the record `name` in `folder`, the store's
    /// directory at `dir_rel`, and its sync of that file: the open handle
    /// with the file it is and how it stood before it was read, or the
    /// record's answer where it does not hold exactly `bytes` in a regular
    /// file (`NotDone`) or its sync failed (`Unknown`).
    fn prove_read<'n>(
        &self,
        folder: &Dir,
        dir_rel: &str,
        name: &'n str,
        bytes: &[u8],
    ) -> std::result::Result<Proving<'n>, Outcome<ProvedFile>> {
        let leaf = OsStr::new(name);
        let rel = child_rel(dir_rel, leaf);
        let failed = |error: io::Error, doing: &str| {
            ChanError::io_with_context(error, format!("{doing} sidecar record {rel} to prove it"))
        };
        let differs = || {
            Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None,
            })
        };
        if let Err(error) = reach!(self.root(), &rel, ProveRead) {
            return Err(Outcome::NotDone(failed(error, "reading")));
        }
        let (file, before) = match read_marked(folder, leaf, &rel, bytes) {
            Ok(Some(read)) => read,
            Ok(None) => return Err(differs()),
            Err(error) => return Err(Outcome::NotDone(error)),
        };
        if let Err(error) =
            reach!(self.root(), &rel, ProveFileSync).and_then(|()| sync_through(&file))
        {
            return Err(Outcome::Unknown(failed(error, "syncing")));
        }
        Ok(Proving {
            rel,
            leaf,
            before,
            _file: file,
        })
    }

    /// A proof's syncs of `folder`, the store's directory at `dir_rel`, and
    /// of every directory above it up to the store's root, which must be
    /// the directories above it still once they are synced. Off Unix a
    /// directory sync is no call and nothing above the directory is opened.
    fn prove_dirs(&self, folder: &Dir, dir_rel: &str) -> Result<()> {
        reach!(self.root(), dir_rel, ProveDirSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_handle(folder))
            .map_err(|error| {
                ChanError::Io(format!("syncing the store directory {dir_rel:?}: {error}"))
            })?;
        reach!(self.root(), dir_rel, ProveClimbSync).map_err(|error| {
            ChanError::io_with_context(
                error,
                format!("syncing the directories above the store directory {dir_rel:?}"),
            )
        })?;
        #[cfg(unix)]
        {
            let (top, at) = (self.fs.climb_top(), Path::new(dir_rel));
            let synced = fs_ops::sync_climb_to(folder, top, at)?;
            fs_ops::climb_still_meets(folder, top, &synced, at)?;
        }
        Ok(())
    }

    /// A proof's end for one record read in `folder`, the directory the
    /// store-relative `dirs` named: the store's root and that directory
    /// must still be at their names ([`stands`](Self::stands)), and the
    /// record's name in the directory must hold the file the proof holds
    /// open, standing as it stood before the proof read it. Answers that
    /// file.
    fn prove_end(
        &self,
        dirs: &[&OsStr],
        folder: &Dir,
        proving: Proving<'_>,
    ) -> Outcome<ProvedFile> {
        let Proving {
            rel,
            leaf,
            before,
            _file,
        } = proving;
        let failed = |error: io::Error| {
            ChanError::io_with_context(error, format!("looking again at sidecar record {rel}"))
        };
        if let Err(error) = reach!(self.root(), &rel, ProveEnd) {
            return Outcome::Unknown(failed(error));
        }
        if !self.stands(dirs, folder) {
            return Outcome::Unknown(moved_away(&rel));
        }
        match before.still_at(folder, leaf) {
            Ok(true) => Outcome::Done(before),
            Ok(false) => Outcome::Unknown(ChanError::Io(format!(
                "sidecar record {rel} is no longer the file that was read, as it was read"
            ))),
            Err(error) => Outcome::Unknown(failed(error)),
        }
    }

    /// Whether the path the store is registered at still holds the root
    /// directory this value opened ([`RootedFs::root_stands`]): the path's
    /// whole number, read now, is the one the root handle answered at its
    /// open. Another directory there, none, a look that fails, and a root
    /// that answered no number at its open are all false.
    fn rooted(&self) -> bool {
        self.fs.root_stands().is_ok()
    }

    /// The end check of a proof, a write or a removal of a record whose
    /// answer is a claim about the store as its path names it: the store's
    /// root must still be at the store's path ([`rooted`](Self::rooted)),
    /// and then the store-relative `dirs` must still name the directory
    /// `dir` ([`still_named`](Self::still_named)), which walks from the
    /// root handle and so sees nothing of a root moved aside.
    fn stands(&self, dirs: &[&OsStr], dir: &Dir) -> bool {
        self.rooted() && self.still_named(dirs, dir)
    }

    /// Whether the record `rel` names is, now, the very file `proved`,
    /// standing as it stood when it was proved ([`ProvedFile`]), in the
    /// store as its path names it: the walk that follows no link reaches
    /// the record's directory, the name is opened once for its metadata
    /// alone, and the store's root and that directory must still be at
    /// their names afterwards ([`stands`](Self::stands)). Any failure to
    /// find out is false. Nothing is read, written or synced.
    pub(crate) fn names_proved(&self, rel: &str, proved: &ProvedFile) -> bool {
        let Ok(path) = fs_ops::validate_rel(rel) else {
            return false;
        };
        let Ok((dirs, leaf)) = split_leaf(&path) else {
            return false;
        };
        let Ok(Reach::Whole { dir, .. }) = self.walk_existing(&dirs) else {
            return false;
        };
        matches!(proved.still_at(&dir, leaf), Ok(true)) && self.stands(&dirs, &dir)
    }

    /// Prove afresh that the record `rel` names is on stable storage under
    /// that name with exactly `bytes`: [`reprove_in`](Self::reprove_in) for
    /// that one record of its directory, with the same steps, syncs and
    /// answers, `Done` carrying the file proved. It writes nothing. A
    /// record with no directory of the store above it is not proved
    /// (`NotDone`).
    pub(crate) fn reprove(&self, rel: &str, bytes: &[u8]) -> Outcome<ProvedFile> {
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        match self.reprove_in(dir, &[(name, bytes)]).pop() {
            Some(answer) => answer,
            None => Outcome::Unknown(ChanError::Io(format!(
                "proving sidecar record {rel} answered nothing"
            ))),
        }
    }

    /// Materialize a cached selector only at a free name. If publication
    /// was uncertain, require a new barrier on precisely the same bytes.
    pub fn materialize_record(&self, rel: &str, bytes: &[u8]) -> Outcome<()> {
        match self.publish_exclusive(rel, bytes) {
            Outcome::Done(_) => Outcome::Done(()),
            Outcome::NotDone(error) => Outcome::NotDone(error),
            Outcome::Unknown(_) => match self.reprove(rel, bytes) {
                Outcome::Done(_) => Outcome::Done(()),
                Outcome::Unknown(error) | Outcome::NotDone(error) => Outcome::Unknown(error),
            },
        }
    }

    /// Create the record `rel` names with exactly `bytes`, only where
    /// nothing has that name, and make all of it durable. An entry found at
    /// the name, of any kind, is another writer's: it is never read,
    /// compared, replaced or removed here.
    ///
    /// In this order: the making walk makes and anchors every directory
    /// from the record's own up to the store's root; `bytes` longer than
    /// the store's bound are refused; the name is looked at without
    /// following it and must hold nothing; `bytes` are written to a
    /// temporary made in the very directory the walk opened, which is
    /// synced (`sync_all`) and then pinned, by a second handle that keeps
    /// the file's whole number its own until the call answers; the
    /// temporary is given the name by a call that takes it only while
    /// nothing has it and shows the whole file at once (a no-replace
    /// rename, or a hard link and an unlink of the temporary's name, never
    /// a copy into place); the record's directory is synced, then every
    /// directory above it up to the store's root, which must still be the
    /// directories above it afterwards (on Unix; off Unix a directory sync
    /// is no call and nothing above is opened); and the store's root must
    /// still be at the store's path, the path, walked again without
    /// following a link, must still name that directory, and the name,
    /// read back there through one handle, must hold the pinned file, by
    /// its whole number, with exactly `bytes` ([`ProvedFile`]). A file
    /// another program put at the name meanwhile, of the same bytes even,
    /// is not the file this call synced.
    ///
    /// `Done`: every step succeeded; it carries the file read back, which
    /// is the record on stable storage, as it stood before its bytes were
    /// read back. `NotDone`: the failure came before the name was given,
    /// the pin's included, or the name was refused, because an entry holds
    /// it (`ChanError::PathAlreadyExists`) or because the filesystem has
    /// no call that shows a whole file at once
    /// (`ChanError::NoReplaceUnsupported`); the name holds what it held and
    /// the temporary is removed. `Unknown`: the call that gives the name
    /// failed in any other way, or a later step did, so the name may hold
    /// the record with nothing saying it would survive a crash.
    pub(crate) fn publish_exclusive(&self, rel: &str, bytes: &[u8]) -> Outcome<ProvedFile> {
        use io::Write as _;

        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let walked =
            split_leaf(&path).and_then(|(dirs, leaf)| Ok((self.walk_making(&dirs)?.0, dirs, leaf)));
        let (parent, dirs, leaf) = match walked {
            Ok(walked) => walked,
            Err(error) => return Outcome::NotDone(error),
        };
        let limit = self.fs.transfer_max_bytes();
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > limit {
            return Outcome::NotDone(ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            });
        }
        let failed = |error: io::Error, doing: &str| {
            ChanError::io_with_context(error, format!("{doing} sidecar record {rel}"))
        };
        match parent.symlink_metadata(leaf) {
            Ok(_) => return Outcome::NotDone(ChanError::PathAlreadyExists(rel.to_string())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Outcome::NotDone(failed(error, "looking at")),
        }
        let staged = fs_ops::AtomicWriteTemp::new(&*parent, fs_ops::AtomicWriteDestination::Create)
            .and_then(|mut tmp| {
                tmp.as_file_mut().write_all(bytes)?;
                Ok(tmp)
            });
        let tmp = match staged {
            Ok(tmp) => tmp,
            Err(error) => return Outcome::NotDone(failed(error, "staging")),
        };
        if let Err(error) = reach!(self.root(), rel, NewTempSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_temp(tmp.as_file()))
        {
            return Outcome::NotDone(ChanError::Io(format!(
                "syncing the temporary of sidecar record {rel}: {error}"
            )));
        }
        // Held until the record is read back: its file's number is given to
        // no other file meanwhile, which is how the read-back knows the
        // temporary from a file put at the name since.
        let pin = match tmp.pin() {
            Ok(pin) => pin,
            Err(error) => return Outcome::NotDone(failed(error, "pinning the temporary of")),
        };
        if let Err(error) =
            reach!(self.root(), rel, NewPublish).and_then(|()| fs_ops::publish_whole_new(tmp, leaf))
        {
            return if error.kind() == io::ErrorKind::AlreadyExists {
                Outcome::NotDone(ChanError::PathAlreadyExists(rel.to_string()))
            } else if crate::no_replace::has_no_whole_arm(&error) {
                Outcome::NotDone(ChanError::NoReplaceUnsupported {
                    path: PathBuf::from(rel),
                })
            } else {
                Outcome::Unknown(failed(error, "publishing"))
            };
        }
        if let Err(error) = reach!(self.root(), rel, NewDirSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_observed(&parent))
        {
            return Outcome::Unknown(ChanError::Io(format!(
                "syncing the directory of sidecar record {rel}: {error}"
            )));
        }
        if let Err(error) = reach!(self.root(), rel, NewClimbSync) {
            return Outcome::Unknown(failed(error, "syncing the directories above"));
        }
        #[cfg(unix)]
        {
            let top = self.fs.climb_top();
            let climbed = fs_ops::sync_climb_to(&parent, top, &path)
                .and_then(|synced| fs_ops::climb_still_meets(&parent, top, &synced, &path));
            if let Err(error) = climbed {
                return Outcome::Unknown(error);
            }
        }
        if let Err(error) = reach!(self.root(), rel, NewEnd) {
            return Outcome::Unknown(failed(error, "reading back"));
        }
        if !self.stands(&dirs, &parent) {
            return Outcome::Unknown(moved_away(rel));
        }
        match read_written(&parent, leaf, rel, bytes, &pin) {
            Ok(Some(file)) => Outcome::Done(file),
            Ok(None) => Outcome::Unknown(ChanError::Io(format!(
                "sidecar record {rel} does not hold the bytes published at its name"
            ))),
            Err(error) => Outcome::Unknown(error),
        }
    }

    /// Remove the record `rel` names, only while its name holds exactly
    /// `bytes`, and make its absence durable; a name that holds nothing is
    /// not touched, and its absence is made durable.
    ///
    /// The walk that follows no link reaches the name's directory once,
    /// and everything else is done in that directory. The name is opened
    /// there without following a link, as a regular file, and read through
    /// that one handle, which is closed before anything is removed. A name
    /// that holds exactly `bytes` is unlinked and its directory synced (on
    /// Unix), as [`remove_reported`](Self::remove_reported) does both, and
    /// the store's root must still be at the store's path and the path,
    /// walked again, must still name that directory. A name that
    /// holds nothing, or whose directory is absent, is never unlinked: its
    /// absence is proved ([`prove_absent`](Self::prove_absent)), so a file
    /// that takes the name after the read is left and refuses the call.
    ///
    /// The read and the unlink are two calls, and nothing here keeps
    /// another writer from the name between them. A caller makes one such
    /// call at a time for a record, as the store of a workspace's moves
    /// does for the records of one move, and every other process is kept
    /// from the store by the workspace's writer lock.
    ///
    /// `Done`: the name holds nothing, the unlink or the absence synced.
    /// `NotDone`: nothing was removed; the name holds anything but exactly
    /// `bytes` in a regular file (`ChanError::WriteConflict`), an entry
    /// took a name read as absent (`ChanError::PathAlreadyExists`), or the
    /// name could not be read. `Unknown`: as
    /// [`remove_reported`](Self::remove_reported) and
    /// [`prove_absent`](Self::prove_absent) answer it.
    pub(crate) fn remove_checked(&self, rel: &str, bytes: &[u8]) -> Outcome<()> {
        let failed = |error: io::Error| {
            ChanError::io_with_context(error, format!("reading sidecar record {rel} to remove it"))
        };
        let conflict = || {
            Outcome::NotDone(ChanError::WriteConflict {
                current_mtime_ns: None,
            })
        };
        if let Err(error) = reach!(self.root(), rel, DropReread) {
            return Outcome::NotDone(failed(error));
        }
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (dirs, leaf) = match split_leaf(&path) {
            Ok(split) => split,
            Err(error) => return Outcome::NotDone(error),
        };
        let (parent, dir_rel) = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, rel }) => (dir, rel),
            Ok(Reach::Short { .. }) => return self.prove_absent(rel),
            Err(error) => return Outcome::NotDone(error),
        };
        let mut file = match open_regular(&parent, leaf, rel) {
            Ok(Some(file)) => file,
            Ok(None) => return self.prove_absent(rel),
            // An entry that is no regular file is not the record.
            Err(ChanError::SpecialFile { .. }) => return conflict(),
            Err(error) => return Outcome::NotDone(error),
        };
        // One byte past the bytes expected tells a longer file apart
        // without reading more of it.
        let bound = u64::try_from(bytes.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut read = Vec::new();
        if let Err(error) = io::Read::read_to_end(&mut io::Read::take(&mut file, bound), &mut read)
        {
            return Outcome::NotDone(failed(error));
        }
        // Closed before the unlink, which a file still open at the name
        // can refuse.
        drop(file);
        if read != bytes {
            return conflict();
        }
        match self.remove_in(&parent, &dir_rel, rel, leaf) {
            Outcome::Done(()) if !self.stands(&dirs, &parent) => Outcome::Unknown(moved_away(rel)),
            removed => removed,
        }
    }

    /// Make it durable that the name `rel` holds nothing, removing nothing:
    /// what a caller that found a name absent does before it counts on the
    /// absence. A removal ([`remove_reported`](Self::remove_reported))
    /// would unlink a file that took the name meanwhile; this never
    /// unlinks.
    ///
    /// The walk that follows no link reaches the name's directory, or the
    /// deepest directory that exists where one on the way is absent, and
    /// that directory is synced as a removal syncs it for a name already
    /// absent (on Unix; off Unix a directory sync is no call). Then the
    /// path is walked again and the name looked at without following it.
    ///
    /// `Done`: the sync returned success and, after it, the store's root is
    /// still at the store's path, the walk ends where it ended before, in
    /// the very directory synced, and nothing has the name. `NotDone`:
    /// after the sync an entry of any kind has the name
    /// (`ChanError::PathAlreadyExists`), which is left as it is; or the
    /// first walk refused a component that is not a directory. `Unknown`:
    /// the sync failed, the second walk or the look failed, or the walk no
    /// longer ends where it did, or the store's root is no longer at its
    /// path, so that another directory may hold the name.
    pub(crate) fn prove_absent(&self, rel: &str) -> Outcome<()> {
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (dirs, leaf) = match split_leaf(&path) {
            Ok(split) => split,
            Err(error) => return Outcome::NotDone(error),
        };
        // Where a walk ends: the directory, its store-relative path, and
        // whether it is the name's own.
        let end = |reach: Reach| match reach {
            Reach::Whole { dir, rel } => (dir, rel, true),
            Reach::Short { dir, rel } => (dir, rel, false),
        };
        let (synced, dir_rel, whole) = match self.walk_existing(&dirs) {
            Ok(reach) => end(reach),
            Err(error) => return Outcome::NotDone(error),
        };
        match self.sync_removal(&synced, &dir_rel) {
            Outcome::Done(()) => {}
            failed => return failed,
        }
        let (now, _, now_whole) = match self.walk_existing(&dirs) {
            Ok(reach) => end(reach),
            Err(error) => return Outcome::Unknown(error),
        };
        if now_whole {
            match now.symlink_metadata(leaf) {
                Ok(_) => return Outcome::NotDone(ChanError::PathAlreadyExists(rel.to_string())),
                Err(error) if holds_no_file(&error) => {}
                Err(error) => {
                    return Outcome::Unknown(ChanError::io_with_context(
                        error,
                        format!("looking again at sidecar record {rel}"),
                    ))
                }
            }
        }
        let same = self.rooted()
            && whole == now_whole
            && matches!(
                (file_identity::dir_node(&now), file_identity::dir_node(&synced)),
                (Ok(now), Ok(synced)) if now == synced
            );
        if !same {
            return Outcome::Unknown(ChanError::Io(format!(
                "the directories on the way to sidecar record {rel} changed while its absence \
                 was synced"
            )));
        }
        Outcome::Done(())
    }

    /// Make durable every removal made in the store's directory `dir`,
    /// removing nothing: what a caller does that cannot tell whether a
    /// removal's own sync of that directory succeeded, as after a call that
    /// unlinked and then failed, or a process that died between the two.
    ///
    /// The walk that follows no link reaches the directory, which is synced
    /// as a removal syncs it (on Unix; off Unix a directory sync is no
    /// call), and the store's root and the directory must still be at
    /// their names afterwards.
    ///
    /// `Done`: the sync returned success, in a directory still at its name
    /// in a store still at its path; or the directory is absent, and so
    /// nothing was ever removed in it. `NotDone`: the walk refused a
    /// component that is not a directory; nothing was synced. `Unknown`:
    /// the sync failed, or the directory or the store's root is no longer
    /// at its name.
    pub(crate) fn sync_removals(&self, dir: &str) -> Outcome<()> {
        let path = match fs_ops::validate_rel(dir) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let dirs: Vec<&OsStr> = path.iter().collect();
        let (folder, dir_rel) = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, rel }) => (dir, rel),
            Ok(Reach::Short { .. }) => return Outcome::Done(()),
            Err(error) => return Outcome::NotDone(error),
        };
        match self.sync_removal(&folder, &dir_rel) {
            Outcome::Done(()) if !self.stands(&dirs, &folder) => Outcome::Unknown(ChanError::Io(
                format!("the store directory {dir} is no longer at its name"),
            )),
            synced => synced,
        }
    }

    /// Whether this name reaches an entry the parent lists under a
    /// different spelling. Such a name cannot take an independent copy.
    pub fn aliases(&self, rel: &str) -> Result<bool> {
        Ok(matches!(self.spelled(rel)?, Spelled::Folded { .. }))
    }

    /// Where the store-relative `rel` is, read from its directory's listing
    /// and never from a look alone, which on a volume that folds case
    /// answers for every spelling of a name: [`Spelled::Listed`] where the
    /// listing holds the name byte for byte, with the entry's number and
    /// kind from a look at the name that follows no link;
    /// [`Spelled::Folded`] where the listing does not hold it while the
    /// look finds an entry, another spelling's; [`Spelled::Absent`]
    /// otherwise, a directory on the way that is absent included. Nothing
    /// lowercases a name: two names are one entry exactly when their
    /// numbers are equal. The walk follows no link and refuses anything but
    /// a directory on the way. No handle of the entry is kept: off Unix the
    /// look opens it for its metadata alone, sharing everything, and closes
    /// it before answering.
    pub(crate) fn spelled(&self, rel: &str) -> Result<Spelled> {
        let path = fs_ops::validate_rel(rel)?;
        let (dirs, leaf) = split_leaf(&path)?;
        match self.walk_existing(&dirs)? {
            Reach::Whole { dir, .. } => self.spelled_in(&dir, rel, leaf),
            Reach::Short { .. } => Ok(Spelled::Absent),
        }
    }

    /// [`spelled`](Self::spelled) for `leaf`, the name of the store-relative
    /// `rel` in its directory `parent`, which a walk opened.
    fn spelled_in(&self, parent: &Dir, rel: &str, leaf: &OsStr) -> Result<Spelled> {
        let dir_rel = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
        let listed = entry_names(parent, dir_rel)?
            .iter()
            .any(|name| name == leaf);
        let looked = self
            .fs
            .number_at(rel, || file_identity::FileNumber::at(parent, leaf))
            .map_err(|error| {
                ChanError::io_with_context(error, format!("looking at the store entry {rel}"))
            })?;
        Ok(match (listed, looked) {
            (_, None) => Spelled::Absent,
            (true, Some((number, kind))) => Spelled::Listed { number, kind },
            (false, Some((number, _))) => Spelled::Folded { number },
        })
    }

    /// Forget what the store remembers at each of the store-relative
    /// `names` and under it: the directories it anchored there and the
    /// copies it made from or to there. An entry a rename moved, or may
    /// have moved, is anchored and copied afresh wherever it is next used.
    fn forget_moved(&self, names: &[&str]) {
        let moved = |key: &str| {
            names.iter().any(|name| {
                key.strip_prefix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        };
        self.anchored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|key, _| !moved(key));
        self.copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|copied| !moved(&copied.from) && !moved(&copied.to));
    }

    /// Rename the store's directory at `from` to `to`, a name that holds
    /// nothing in any spelling, and make the rename durable: a directory
    /// is never renamed onto a name that holds anything, and never between
    /// two spellings of one name in one call.
    ///
    /// In this order: `from` must be listed in its directory as a directory
    /// ([`spelled`](Self::spelled)), its number kept, and no handle of it
    /// or of anything under it outlives that look, so a handle a caller
    /// still holds there is that caller's to close first (off Unix the
    /// rename is refused while one is open); the making walk makes and
    /// anchors `to`'s directory, and `to` must hold nothing, listed or
    /// answered for by another spelling; the directory is renamed by the
    /// call that refuses an existing name (or on Unix without it, a look
    /// and a plain rename under the process lock, which move a directory
    /// and nothing else); what the store remembers at either name and
    /// under it is forgotten, whatever the call answered; the directory
    /// `from` was in is synced, then the one `to` is in (on Unix; off Unix
    /// a directory sync is no call); and `to` must be listed holding the
    /// directory kept, `from` must hold nothing, and the store's root and
    /// both directories must still be at their names.
    ///
    /// `Done`: all of it. `NotDone`: nothing was renamed: `from` holds no
    /// directory of its own (`ChanError::NotFound` where it holds nothing
    /// or is another spelling's), `to` holds an entry in some spelling or
    /// the call found one there (`ChanError::PathAlreadyExists`), a walk
    /// or a look failed before the rename, or the rename failed with
    /// `from` still listed holding the directory and `to` holding nothing.
    /// `Unknown`: the rename failed otherwise, a sync failed, or the last
    /// looks did not find the directory at `to` alone; the directory may
    /// be at either name, with nothing saying where it would be after a
    /// crash.
    pub(crate) fn rename_tree_no_replace(&self, from: &str, to: &str) -> Outcome<()> {
        self.rename_entry(from, to, file_identity::EntryKind3::Directory)
    }

    /// [`rename_tree_no_replace`](Self::rename_tree_no_replace) for the
    /// regular file at `from`, renamed to `to` by the call that gives an
    /// entry a name that holds nothing, keeping its inode: the native
    /// rename, or a link and an unlink. Since that call answers success
    /// where its unlink of `from` failed, it is the last look that decides:
    /// `from` still listed is `Unknown`.
    fn rename_file_no_replace(&self, from: &str, to: &str) -> Outcome<()> {
        self.rename_entry(from, to, file_identity::EntryKind3::File)
    }

    /// The one body of [`rename_tree_no_replace`](Self::rename_tree_no_replace)
    /// and [`rename_file_no_replace`](Self::rename_file_no_replace): the
    /// entry at `from` must be of the kind `kind`.
    fn rename_entry(&self, from: &str, to: &str, kind: file_identity::EntryKind3) -> Outcome<()> {
        use file_identity::EntryKind3;

        let (from_path, to_path) = match (fs_ops::validate_rel(from), fs_ops::validate_rel(to)) {
            (Ok(from_path), Ok(to_path)) => (from_path, to_path),
            (Err(error), _) | (_, Err(error)) => return Outcome::NotDone(error),
        };
        let ((from_dirs, from_leaf), (to_dirs, to_leaf)) =
            match (split_leaf(&from_path), split_leaf(&to_path)) {
                (Ok(from_split), Ok(to_split)) => (from_split, to_split),
                (Err(error), _) | (_, Err(error)) => return Outcome::NotDone(error),
            };
        let from_parent = match self.walk_existing(&from_dirs) {
            Ok(Reach::Whole { dir, .. }) => dir,
            Ok(Reach::Short { .. }) => {
                return Outcome::NotDone(ChanError::NotFound(from.to_string()))
            }
            Err(error) => return Outcome::NotDone(error),
        };
        let number = match self.spelled_in(&from_parent, from, from_leaf) {
            Ok(Spelled::Listed {
                number,
                kind: found,
            }) if found == kind => number,
            Ok(Spelled::Listed { .. }) => {
                return Outcome::NotDone(ChanError::Io(format!(
                    "the store entry {from} is not the {} it is renamed as",
                    if kind == EntryKind3::File {
                        "regular file"
                    } else {
                        "directory"
                    }
                )))
            }
            Ok(Spelled::Absent | Spelled::Folded { .. }) => {
                return Outcome::NotDone(ChanError::NotFound(from.to_string()))
            }
            Err(error) => return Outcome::NotDone(error),
        };
        let to_parent = match self.walk_making(&to_dirs) {
            Ok((dir, _)) => dir,
            Err(error) => return Outcome::NotDone(error),
        };
        match self.spelled_in(&to_parent, to, to_leaf) {
            Ok(Spelled::Absent) => {}
            Ok(Spelled::Listed { .. } | Spelled::Folded { .. }) => {
                return Outcome::NotDone(ChanError::PathAlreadyExists(to.to_string()))
            }
            Err(error) => return Outcome::NotDone(error),
        }
        let renamed = reach!(self.root(), from, TreeRename).and_then(|()| {
            if kind == EntryKind3::File {
                crate::no_replace::publish_inode_between(
                    &from_parent,
                    from_leaf,
                    &to_parent,
                    to_leaf,
                )
            } else {
                crate::no_replace::move_dir_between(&from_parent, from_leaf, &to_parent, to_leaf)
            }
        });
        self.forget_moved(&[from, to]);
        if let Err(error) = renamed {
            if error.kind() == io::ErrorKind::AlreadyExists {
                return Outcome::NotDone(ChanError::PathAlreadyExists(to.to_string()));
            }
            let unmoved = matches!(
                self.spelled_in(&from_parent, from, from_leaf),
                Ok(Spelled::Listed { number: now, .. }) if now == number
            ) && matches!(
                self.spelled_in(&to_parent, to, to_leaf),
                Ok(Spelled::Absent)
            );
            let error = ChanError::io_with_context(
                error,
                format!("renaming the store entry {from} to {to}"),
            );
            return if unmoved {
                Outcome::NotDone(error)
            } else {
                Outcome::Unknown(error)
            };
        }
        let synced = reach!(self.root(), from, TreeFromSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_handle(&from_parent))
            .and_then(|()| reach!(self.root(), to, TreeToSync).map_err(ChanError::from))
            .and_then(|()| fs_ops::sync_dir_handle(&to_parent));
        if let Err(error) = synced {
            return Outcome::Unknown(ChanError::Io(format!(
                "syncing the directories of the store entry {from} renamed to {to}: {error}"
            )));
        }
        if let Err(error) = reach!(self.root(), to, TreeEnd) {
            return Outcome::Unknown(ChanError::io_with_context(
                error,
                format!("looking again at the store entry {from} renamed to {to}"),
            ));
        }
        let landed = matches!(
            self.spelled_in(&to_parent, to, to_leaf),
            Ok(Spelled::Listed { number: now, .. }) if now == number
        ) && matches!(
            self.spelled_in(&from_parent, from, from_leaf),
            Ok(Spelled::Absent)
        ) && self.stands(&from_dirs, &from_parent)
            && self.stands(&to_dirs, &to_parent);
        if landed {
            Outcome::Done(())
        } else {
            Outcome::Unknown(ChanError::Io(format!(
                "the store entry {from} renamed to {to} is not at its new name alone, or a \
                 directory of the two is no longer at its name"
            )))
        }
    }

    /// The walk to the directory of the store-relative `rel` and what its
    /// name holds there, for a barrier's look ([`Placed`]).
    fn placed_at(&self, rel: &str) -> Result<Placed> {
        let path = fs_ops::validate_rel(rel)?;
        let (dirs, leaf) = split_leaf(&path)?;
        Ok(match self.walk_existing(&dirs)? {
            Reach::Whole { dir, rel: dir_rel } => {
                let spelled = self.spelled_in(&dir, rel, leaf)?;
                Placed {
                    dir,
                    dir_rel,
                    whole: true,
                    spelled,
                }
            }
            Reach::Short { dir, rel: dir_rel } => Placed {
                dir,
                dir_rel,
                whole: false,
                spelled: Spelled::Absent,
            },
        })
    }

    /// Make durable an entry of the store found at `at`, where a rename
    /// would have put it, and the absence of every name of `gone`, which a
    /// rename would have emptied, renaming and removing nothing: what a
    /// caller does before it counts on a rename it finds made, by this
    /// process or another, whose syncs may have failed or never run. With
    /// `at` `None` it makes the absence of `gone` alone durable.
    ///
    /// In this order: `at` must be listed in its directory
    /// ([`spelled`](Self::spelled)), its number and kind kept, and each
    /// name of `gone` must hold nothing, or be another spelling of the
    /// entry at `at` (by its number); what the store remembers at each
    /// name and under it is forgotten; where the entry is a regular file
    /// its bytes are synced through one handle that follows no link and
    /// holds the number kept, which stays open until the call answers (on
    /// Unix; off Unix a handle opened to read cannot flush its file, and
    /// none is opened); the directory of each name is synced, each
    /// directory once, the deepest that exists where one on the way is
    /// absent (on Unix; off Unix a directory sync is no call); and each
    /// name is looked at again, every answer as before, `at` holding the
    /// number read through that handle where one is open, the walk ending
    /// in the very directory it ended in before, and the store's root
    /// still at the store's path.
    ///
    /// `Done`: all of it. `NotDone`: the first looks failed, found no entry
    /// listed at `at`, or found a name of `gone` holding an entry that is
    /// not the one at `at` (`ChanError::PathAlreadyExists`); nothing was
    /// synced. `Unknown`: a later step failed, or the second looks differ
    /// from the first.
    pub(crate) fn reprove_placed(&self, at: Option<&str>, gone: &[&str]) -> Outcome<()> {
        let names: Vec<&str> = at.into_iter().chain(gone.iter().copied()).collect();
        let mut first = Vec::with_capacity(names.len());
        for name in &names {
            let looked = reach!(self.root(), name, PlacedLook)
                .map_err(ChanError::from)
                .and_then(|()| self.placed_at(name));
            match looked {
                Ok(placed) => first.push(placed),
                Err(error) => return Outcome::NotDone(error),
            }
        }
        let kept = match (at, first.first().map(|placed| placed.spelled)) {
            (Some(_), Some(Spelled::Listed { number, kind })) => Some((number, kind)),
            (Some(at), _) => return Outcome::NotDone(ChanError::NotFound(at.to_string())),
            (None, _) => None,
        };
        let gone_looks = first.iter().skip(usize::from(at.is_some()));
        for (name, placed) in gone.iter().zip(gone_looks) {
            let free = match placed.spelled {
                Spelled::Absent => true,
                Spelled::Folded { number } => kept.is_some_and(|(held, _)| held == number),
                Spelled::Listed { .. } => false,
            };
            if !free {
                return Outcome::NotDone(ChanError::PathAlreadyExists((*name).to_string()));
            }
        }
        self.forget_moved(&names);
        let pinned = match (at, kept, first.first()) {
            (Some(at), Some((number, file_identity::EntryKind3::File)), Some(placed)) => {
                match self.sync_placed_file(&placed.dir, at, number) {
                    Ok(pinned) => pinned,
                    Err(error) => return Outcome::Unknown(error),
                }
            }
            _ => None,
        };
        let mut synced: Vec<&str> = Vec::with_capacity(first.len());
        for placed in &first {
            if synced.contains(&placed.dir_rel.as_str()) {
                continue;
            }
            synced.push(&placed.dir_rel);
            let sync = reach!(self.root(), &placed.dir_rel, PlacedSync)
                .map_err(ChanError::from)
                .and_then(|()| fs_ops::sync_dir_handle(&placed.dir));
            if let Err(error) = sync {
                return Outcome::Unknown(ChanError::Io(format!(
                    "syncing the store directory {:?}: {error}",
                    placed.dir_rel
                )));
            }
        }
        for (index, (name, before)) in names.iter().zip(&first).enumerate() {
            let again = reach!(self.root(), name, PlacedEnd)
                .map_err(ChanError::from)
                .and_then(|()| self.placed_at(name));
            let now = match again {
                Ok(now) => now,
                Err(error) => return Outcome::Unknown(error),
            };
            // `at`, the first name, must hold the file the pinned handle
            // synced: the number read through that handle now.
            let synced_file = match pinned.as_ref().filter(|_| index == 0) {
                Some(file) => matches!(
                    (
                        self.fs
                            .number_at(name, || file_identity::FileNumber::of_handle(file)),
                        now.spelled,
                    ),
                    (Ok(held), Spelled::Listed { number, .. }) if held == number
                ),
                None => true,
            };
            let same = synced_file
                && now.spelled == before.spelled
                && now.whole == before.whole
                && now.dir_rel == before.dir_rel
                && matches!(
                    (file_identity::dir_node(&now.dir), file_identity::dir_node(&before.dir)),
                    (Ok(now), Ok(before)) if now == before
                );
            if !same {
                return Outcome::Unknown(ChanError::Io(format!(
                    "the store entry at {name} changed while its place was synced"
                )));
            }
        }
        if !self.rooted() {
            return Outcome::Unknown(ChanError::Io(
                "the store's root is no longer at its path".to_string(),
            ));
        }
        Outcome::Done(())
    }

    /// Sync the bytes of the regular file `rel` names in its directory
    /// `parent`, through one handle that follows no link and must hold the
    /// file numbered `number`, and answer that handle: while it is open the
    /// file's number is given to no other file, so the same number at the
    /// name later is the file that was synced.
    #[cfg(unix)]
    fn sync_placed_file(
        &self,
        parent: &Dir,
        rel: &str,
        number: file_identity::FileNumber,
    ) -> Result<Option<cap_std::fs::File>> {
        reach!(self.root(), rel, PlacedFileSync)?;
        let leaf = OsStr::new(rel.rsplit_once('/').map_or(rel, |(_, leaf)| leaf));
        let file = open_regular(parent, leaf, rel)?.ok_or_else(|| {
            ChanError::Io(format!("the store file {rel} went away before its sync"))
        })?;
        let held = self
            .fs
            .number_at(rel, || file_identity::FileNumber::of_handle(&file))
            .map_err(|error| ChanError::io_with_context(error, format!("numbering {rel}")))?;
        if held != number {
            return Err(ChanError::Io(format!(
                "the store file {rel} was replaced before its sync"
            )));
        }
        sync_through(&file)
            .map_err(|error| ChanError::io_with_context(error, format!("syncing {rel}")))?;
        Ok(Some(file))
    }

    /// Off Unix a handle opened to read cannot flush its file, so a barrier
    /// opens none and syncs nothing.
    #[cfg(not(unix))]
    fn sync_placed_file(
        &self,
        parent: &Dir,
        rel: &str,
        number: file_identity::FileNumber,
    ) -> Result<Option<cap_std::fs::File>> {
        let _ = (parent, rel, number);
        Ok(None)
    }

    /// Move the store's entry between its recorded names: from `from`,
    /// through `tmp` where given, to `to`, resuming from wherever an
    /// earlier call, or a process that died, left it. All three are
    /// store-relative paths, each used as it is given. `tmp` is the name
    /// between, of the caller's own: the move's name in the store's
    /// `moves-tmp` directory, outside the directory of `from` and `to`, so
    /// that each of the two renames takes the entry from one directory to
    /// another, and the first makes `moves-tmp` where it is absent.
    /// `kinds` says what the entry may be ([`Relocated`]).
    ///
    /// The two or three names are looked at first
    /// ([`spelled`](Self::spelled)), and the looks decide everything. Where
    /// `kinds` is a directory alone, a name listed holding an entry of any
    /// other kind is refused by its name before anything else is judged. A
    /// name holds the entry where it is listed; it is free where it holds
    /// nothing, or is another spelling of the entry a name holds. The entry
    /// at `from`, every other name free, takes the rename to `tmp` and then
    /// the rename to `to` (the one rename to `to` where there is no `tmp`);
    /// at `tmp`, it is proved there with `from` free
    /// ([`reprove_placed`](Self::reprove_placed)) and then renamed to `to`;
    /// at `to`, it is proved there with the others free; at no name, the
    /// absence of every name is proved. A rename is
    /// [`rename_tree_no_replace`](Self::rename_tree_no_replace) for a
    /// directory and the same steps for a regular file. Anything else, two
    /// names that hold an entry, a name that is another spelling of an
    /// entry no name of these holds, an entry that is neither a directory
    /// nor a regular file, or a regular file at any of the names where
    /// `from` and `to` are in two directories or with a `tmp` given outside
    /// `moves-tmp`, is refused with nothing moved. An entry at `from` that
    /// `to` is another spelling of, with no `tmp`, is refused by the rename
    /// itself, since `to` is not free of entries in every spelling.
    ///
    /// A regular file listed with one number at the two names of one
    /// rename, `from` and `tmp` or `tmp` and `to`, is that rename's link
    /// made and its unlink not, as a link and an unlink leave a file whose
    /// unlink failed or whose process died between the two: once every
    /// other look has passed, the earlier name is unlinked while it still
    /// holds that very file, and the call goes on from the later name, whose
    /// proof syncs the directory the unlink changed; once that unlink is
    /// made, an answer of the call that is not `Done` is `Unknown`. `from`
    /// and `to` of one
    /// number while `tmp` is free are no rename's step, but two names of one
    /// file: they are refused, with nothing unlinked.
    ///
    /// One more entry is not refused: where exactly one of `from` and `tmp`
    /// holds the entry, and `to` is listed holding a directory of another
    /// number, such as the tree of empty directories the histories of a
    /// document once at `to` leave behind, that tree is removed when it
    /// holds directories alone ([`prune_empty_tree`](Self::prune_empty_tree)),
    /// after every look has passed and before anything else, and the call
    /// goes on as for a `to` that holds nothing. Only `to` is ever removed,
    /// never `from`, `tmp`, a name another spelling answers for, or a `to`
    /// that holds the entry while no other name does; a tree there that
    /// holds anything but directories is refused, with nothing removed.
    ///
    /// `Done`: the entry is at `to`, or no name holds anything, durably on
    /// Unix (off Unix a directory sync is no call). `NotDone`: the entry was
    /// not moved and no name was unlinked by this call, though empty
    /// directories at `to` may have been removed, each removal synced: a
    /// look failed, the first removal, the unlink, a rename or a proof
    /// answered `NotDone`, which is the answer, or the names were refused
    /// (`ChanError::PathAlreadyExists`). `Unknown`: a rename, a removal, an
    /// unlink or a sync this call made may not be durable, a proof of an
    /// entry found in place failed after its first look, or a step after a
    /// first rename or the unlink this call made was not made; the same
    /// call again settles it.
    pub(crate) fn relocate(
        &self,
        from: &str,
        tmp: Option<&str>,
        to: &str,
        kinds: Relocated,
    ) -> Outcome<()> {
        use file_identity::EntryKind3;

        let names: Vec<&str> = [Some(from), tmp, Some(to)].into_iter().flatten().collect();
        let mut looks = Vec::with_capacity(names.len());
        for name in &names {
            match self.spelled(name) {
                Ok(spelled) => looks.push(spelled),
                Err(error) => return Outcome::NotDone(error),
            }
        }
        let refused = |name: &str| Outcome::NotDone(ChanError::PathAlreadyExists(name.to_string()));
        // A caller that moves a directory alone takes no other kind of
        // entry at any of its names, whatever the other looks say.
        if kinds == Relocated::Directory {
            for (name, look) in names.iter().zip(&looks) {
                if matches!(look, Spelled::Listed { kind, .. } if *kind != EntryKind3::Directory) {
                    return refused(name);
                }
            }
        }
        let last = names.len() - 1;
        // A file of one number at both names of one rename, and at no third
        // name, is that rename's link without its unlink: the earlier name
        // is taken as free here, and is unlinked once every look passed.
        let mut linked = None;
        if tmp.is_some() {
            let one_file = |earlier: usize| match (looks[earlier], looks[earlier + 1]) {
                (
                    Spelled::Listed {
                        number,
                        kind: EntryKind3::File,
                    },
                    Spelled::Listed {
                        number: later,
                        kind: EntryKind3::File,
                    },
                ) => (number == later).then_some((earlier, later)),
                _ => None,
            };
            if let (Some(step), None) | (None, Some(step)) = (one_file(0), one_file(1)) {
                linked = Some(step);
                looks[step.0] = Spelled::Absent;
            }
        }
        // The one name that holds the entry, with its number and kind:
        // first the one of `from` and `tmp`.
        let mut holder = None;
        for (at, look) in looks[..last].iter().enumerate() {
            if let Spelled::Listed { number, kind } = *look {
                if holder.is_some() {
                    return refused(names[at]);
                }
                holder = Some((at, number, kind));
            }
        }
        // A directory of its own at `to` beside the entry at another name
        // is cleared below where it is a tree of empty directories alone;
        // anything else listed at `to` holds the entry.
        let clear = matches!(
            looks[last],
            Spelled::Listed {
                number,
                kind: EntryKind3::Directory,
            } if holder.is_some_and(|(_, held, _)| held != number)
        );
        if let (false, Spelled::Listed { number, kind }) = (clear, looks[last]) {
            if holder.is_some() {
                return refused(to);
            }
            holder = Some((last, number, kind));
        }
        for (name, look) in names.iter().zip(&looks) {
            if let Spelled::Folded { number } = *look {
                if holder.is_none_or(|(_, held, _)| held != number) {
                    return refused(name);
                }
            }
        }
        if let Some((at, _, kind)) = holder {
            if !matches!(kind, EntryKind3::Directory | EntryKind3::File) {
                return refused(names[at]);
            }
            // A regular file is renamed only between two names of one
            // directory, through a name in `moves-tmp` where a `tmp` is
            // given, so no rename put one at any of the names otherwise.
            fn directory(name: &str) -> Option<&str> {
                name.rsplit_once('/').map(|(dir, _)| dir)
            }
            let between =
                tmp.is_none_or(|tmp| directory(tmp) == Some(crate::move_intent::MOVES_TMP));
            if kind == EntryKind3::File && !(directory(from) == directory(to) && between) {
                return refused(names[at]);
            }
        }
        if clear {
            match self.prune_empty_tree(to) {
                Outcome::Done(()) => {}
                pruned => return pruned,
            }
        }
        // The link was made and its unlink was not: the earlier name goes
        // while it still holds the file the later name holds.
        let mut unlinked = false;
        if let Some((earlier, number)) = linked {
            match self.unlink_second_name(names[earlier], number) {
                Outcome::Done(made) => unlinked = made,
                Outcome::NotDone(error) => return Outcome::NotDone(error),
                Outcome::Unknown(error) => return Outcome::Unknown(error),
            }
        }
        let placed = match holder {
            None => self.reprove_placed(None, &names),
            Some((at, _, _)) if at + 1 == names.len() => {
                self.reprove_placed(Some(to), &names[..at])
            }
            Some((at, _, kind)) => {
                let leg = |from: &str, to: &str| {
                    if kind == EntryKind3::File {
                        self.rename_file_no_replace(from, to)
                    } else {
                        self.rename_tree_no_replace(from, to)
                    }
                };
                // The entry is at `from`, or with a name between, at `from`
                // or at `tmp`: the last name was answered above.
                match tmp {
                    None => leg(from, to),
                    Some(tmp) if at == 0 => match leg(from, tmp) {
                        // The entry left its source in this call: a second
                        // rename not made leaves it where no answer but an
                        // uncertain one says.
                        Outcome::Done(()) => match leg(tmp, to) {
                            Outcome::NotDone(error) => Outcome::Unknown(error),
                            second => second,
                        },
                        first => first,
                    },
                    Some(tmp) => match self.reprove_placed(Some(tmp), &[from]) {
                        Outcome::Done(()) => leg(tmp, to),
                        proved => proved,
                    },
                }
            }
        };
        // A name of the file unlinked in this call is a change made: the
        // file is where no answer but `Done` or an uncertain one says.
        match placed {
            Outcome::NotDone(error) if unlinked => Outcome::Unknown(error),
            placed => placed,
        }
    }

    /// Unlink the store-relative `rel` while it holds the regular file
    /// numbered `number`, which a second name of the store holds as well,
    /// through the directory the walk to `rel` opened: the look and the
    /// unlink of [`move_private::remove_own`](crate::move_private::remove_own),
    /// so an entry of any other number or kind at the name is left. Nothing
    /// is synced: the caller's proof of the second name syncs the
    /// directory. `Done(true)`: the name was unlinked here; `Done(false)`:
    /// it was found holding nothing. `NotDone`: nothing was unlinked
    /// (`ChanError::PathAlreadyExists` for another entry at the name).
    fn unlink_second_name(&self, rel: &str, number: file_identity::FileNumber) -> Outcome<bool> {
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let dirs = match split_leaf(&path) {
            Ok((dirs, _)) => dirs,
            Err(error) => return Outcome::NotDone(error),
        };
        let parent = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, .. }) => dir,
            Ok(Reach::Short { .. }) => return Outcome::Done(false),
            Err(error) => return Outcome::NotDone(error),
        };
        let unlinking = || format!("unlinking the second name {rel} of a store file");
        if let Err(error) = reach!(self.root(), rel, Unlink) {
            return Outcome::NotDone(ChanError::io_with_context(error, unlinking()));
        }
        let at = crate::move_private::NameAt {
            fs: &self.fs,
            parent: &parent,
            rel,
        };
        match crate::move_private::remove_own(&at, number) {
            Ok(made) => Outcome::Done(made),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Outcome::NotDone(ChanError::PathAlreadyExists(rel.to_string()))
            }
            Err(error) => Outcome::NotDone(ChanError::io_with_context(error, unlinking())),
        }
    }

    /// Remove the tree of empty directories at the store-relative `rel`,
    /// the name a move's entry is renamed onto, and make each removal
    /// durable: what [`relocate`](Self::relocate) does before it renames an
    /// entry onto a name that holds another directory, as the histories of
    /// a document once there leave behind.
    ///
    /// In this order: the whole tree is walked first, reading only, one
    /// directory at a time through a handle that follows no link, each
    /// listed whole by a listing that hides no name: it must hold
    /// directories alone, every name valid UTF-8, none deeper than
    /// [`PRUNE_DEPTH`] below `rel`, and no more than [`PRUNE_DIRS`]
    /// directories in all. Only then is each directory removed, after every
    /// directory in it, by the directory that holds it, its own handle
    /// closed first (off Unix a directory cannot be removed while a handle
    /// that does not share its deletion is open on it), and the directory
    /// it was in is synced after each removal (on Unix; off Unix a
    /// directory sync is no call). What the store remembers at `rel` and
    /// under it is then forgotten ([`forget_moved`](Self::forget_moved)),
    /// whatever the removals answered, and `rel` must hold nothing.
    ///
    /// `Done`: every directory of the tree is removed, each removal synced,
    /// and `rel` holds nothing. `NotDone`: only empty directories, each
    /// removal synced, can have gone: the first walk found anything but a
    /// directory, a name that is not valid UTF-8 or a tree past a cap, or
    /// failed, and nothing was removed (`ChanError::PathAlreadyExists`); a
    /// removal found its directory no longer empty, or `rel` holds an entry
    /// again after the removals (`ChanError::PathAlreadyExists`); or the
    /// removal walk failed before its first removal was made, removing
    /// nothing. `Unknown`: the removal walk, a removal, a sync or the last
    /// look failed otherwise after a removal was made.
    fn prune_empty_tree(&self, rel: &str) -> Outcome<()> {
        /// A directory of the tree: its handle, its name in the directory
        /// that holds it, its store-relative path, and the names in it not
        /// yet visited.
        struct Visit {
            dir: Dir,
            leaf: OsString,
            rel: String,
            names: Vec<OsString>,
        }
        // The directory `leaf` names in `parent`, opened without following
        // a link and listed whole; `None` where the name holds anything
        // else, or nothing.
        let open = |parent: &Dir, leaf: &OsStr, rel: String| -> Result<Option<Visit>> {
            let dir = match step(parent, leaf) {
                Ok(Step::Dir(dir, _)) => dir,
                Ok(Step::Absent | Step::NotDir(_)) => return Ok(None),
                Err(error) => {
                    let context = format!("opening the store directory {rel}");
                    return Err(ChanError::io_with_context(error, context));
                }
            };
            let names = entry_names(&dir, &rel)?;
            Ok(Some(Visit {
                dir,
                leaf: leaf.to_os_string(),
                rel,
                names,
            }))
        };
        let refused = || ChanError::PathAlreadyExists(rel.to_string());
        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (dirs, leaf) = match split_leaf(&path) {
            Ok(split) => split,
            Err(error) => return Outcome::NotDone(error),
        };
        let (parent, parent_rel) = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, rel }) => (dir, rel),
            Ok(Reach::Short { .. }) | Err(_) => return Outcome::NotDone(refused()),
        };

        // The walk that only reads: directories alone, within the caps.
        let only_directories = || {
            let Ok(Some(top)) = open(&parent, leaf, rel.to_string()) else {
                return false;
            };
            let mut stack = vec![top];
            let mut seen = 1;
            loop {
                let depth = stack.len();
                let Some(at) = stack.last_mut() else {
                    return true;
                };
                let Some(name) = at.names.pop() else {
                    stack.pop();
                    continue;
                };
                if name.to_str().is_none() || depth > PRUNE_DEPTH || seen == PRUNE_DIRS {
                    return false;
                }
                match open(&at.dir, &name, child_rel(&at.rel, &name)) {
                    Ok(Some(visit)) => {
                        seen += 1;
                        stack.push(visit);
                    }
                    Ok(None) | Err(_) => return false,
                }
            }
        };
        if !only_directories() {
            return Outcome::NotDone(refused());
        }

        // Each directory after every directory in it, by the directory
        // that holds it, its own handle closed first. The caps are the first
        // walk's: a directory made since is removed only if it is empty.
        let removal = 'removal: {
            let mut removed = false;
            let failed = |removed: bool, error| {
                if removed {
                    Outcome::Unknown(error)
                } else {
                    Outcome::NotDone(error)
                }
            };
            let mut stack = match open(&parent, leaf, rel.to_string()) {
                Ok(Some(top)) => vec![top],
                Ok(None) => break 'removal Outcome::NotDone(refused()),
                Err(error) => break 'removal Outcome::NotDone(error),
            };
            loop {
                let Some(at) = stack.last_mut() else {
                    break 'removal Outcome::Done(());
                };
                if let Some(name) = at.names.pop() {
                    match open(&at.dir, &name, child_rel(&at.rel, &name)) {
                        Ok(Some(visit)) => stack.push(visit),
                        // Anything else keeps the directory that holds it
                        // from being removed.
                        Ok(None) => {}
                        Err(error) => break 'removal failed(removed, error),
                    }
                    continue;
                }
                let Some(Visit {
                    dir,
                    leaf: gone_leaf,
                    rel: gone,
                    ..
                }) = stack.pop()
                else {
                    break 'removal Outcome::Done(());
                };
                drop(dir);
                let (holder, holder_rel) =
                    stack.last().map_or((&*parent, parent_rel.as_str()), |up| {
                        (&up.dir, up.rel.as_str())
                    });
                let removing = reach!(self.root(), &gone, PruneRemove)
                    .and_then(|()| holder.remove_dir(Path::new(&gone_leaf)));
                match removing {
                    Ok(()) => removed = true,
                    // POSIX lets `rmdir` refuse a directory that holds an
                    // entry with either `ENOTEMPTY` or `EEXIST`.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                        ) =>
                    {
                        break 'removal Outcome::NotDone(refused());
                    }
                    Err(error) => {
                        let context = format!("removing the empty store directory {gone}");
                        break 'removal failed(removed, ChanError::io_with_context(error, context));
                    }
                }
                let synced = reach!(self.root(), holder_rel, PruneSync)
                    .map_err(ChanError::from)
                    .and_then(|()| fs_ops::sync_dir_handle(holder));
                if let Err(error) = synced {
                    break 'removal Outcome::Unknown(ChanError::Io(format!(
                        "syncing the store directory {holder_rel:?} after removing {gone}: {error}"
                    )));
                }
            }
        };
        self.forget_moved(&[rel]);
        match removal {
            Outcome::Done(()) => {}
            answer => return answer,
        }
        match self.spelled(rel) {
            Ok(Spelled::Absent) => Outcome::Done(()),
            Ok(Spelled::Listed { .. } | Spelled::Folded { .. }) => Outcome::NotDone(refused()),
            Err(error) => Outcome::Unknown(error),
        }
    }

    /// Replace the record `rel` names, which must hold exactly `prior`,
    /// with exactly `next`, and make all of it durable. Nothing is unlinked:
    /// the name holds a whole record at every instant, `prior` until one
    /// rename gives it `next`.
    ///
    /// In this order: the walk that follows no link must reach the
    /// record's directory, and makes none; `next` longer than the store's
    /// bound is refused; `next` is written to a temporary made in the very
    /// directory the walk opened, which is synced (`sync_all`) and then
    /// pinned, by a second handle that keeps the file's whole number its
    /// own until the call answers; the name is opened once in that
    /// directory, without following a link and as a regular file, and read
    /// through that one handle, which must show exactly `prior` and is
    /// closed before anything else is done; the temporary is renamed over
    /// the name; the record's directory is synced, then every directory
    /// above it up to the store's root, which must still be the
    /// directories above it afterwards (on Unix; off Unix a directory sync
    /// is no call and nothing above is opened); and the store's root must
    /// still be at the store's path, the path, walked again without
    /// following a link, must still name that directory, and the name,
    /// read back there through one handle, must hold the pinned file, by
    /// its whole number, with exactly `next` ([`ProvedFile`]). A file
    /// another program put at the name meanwhile, of the same bytes even,
    /// is not the file this call synced.
    ///
    /// The read of `prior` and the rename are two calls, and nothing here
    /// keeps another writer from the name between them. A caller makes one
    /// such call at a time for a record, as the store of a workspace's
    /// moves does for the records of one move, and every other process is
    /// kept from the store by the workspace's writer lock.
    ///
    /// `Done`: every step succeeded; it carries the file read back, which
    /// is the new record on stable storage, as it stood before its bytes
    /// were read back. `NotDone`: the failure came before the rename, the
    /// pin's included, so the name holds what it held, and the temporary
    /// is removed; a name that holds anything but exactly `prior` in a
    /// regular file, nothing included, is refused
    /// (`ChanError::WriteConflict`, or `ChanError::SpecialFile` for an
    /// entry that is no regular file).
    /// `Unknown`: the rename failed, or a later step did, so the name may
    /// hold either record, with nothing saying `next` would survive a
    /// crash.
    pub(crate) fn replace_checked(
        &self,
        rel: &str,
        prior: &[u8],
        next: &[u8],
    ) -> Outcome<ProvedFile> {
        use io::Write as _;

        let path = match fs_ops::validate_rel(rel) {
            Ok(path) => path,
            Err(error) => return Outcome::NotDone(error),
        };
        let (dirs, leaf) = match split_leaf(&path) {
            Ok(split) => split,
            Err(error) => return Outcome::NotDone(error),
        };
        let parent = match self.walk_existing(&dirs) {
            Ok(Reach::Whole { dir, .. }) => dir,
            Ok(Reach::Short { .. }) => {
                return Outcome::NotDone(ChanError::NotFound(format!(
                    "the directory of sidecar record {rel}"
                )))
            }
            Err(error) => return Outcome::NotDone(error),
        };
        let limit = self.fs.transfer_max_bytes();
        let size = u64::try_from(next.len()).unwrap_or(u64::MAX);
        if size > limit {
            return Outcome::NotDone(ChanError::WriteTooLarge {
                kind: "bytes",
                size,
                limit,
            });
        }
        let failed = |error: io::Error, doing: &str| {
            ChanError::io_with_context(error, format!("{doing} sidecar record {rel}"))
        };
        let staged =
            fs_ops::AtomicWriteTemp::new(&*parent, fs_ops::AtomicWriteDestination::Replace)
                .and_then(|mut tmp| {
                    tmp.as_file_mut().write_all(next)?;
                    Ok(tmp)
                });
        let tmp = match staged {
            Ok(tmp) => tmp,
            Err(error) => return Outcome::NotDone(failed(error, "staging")),
        };
        if let Err(error) = reach!(self.root(), rel, SwapTempSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_temp(tmp.as_file()))
        {
            return Outcome::NotDone(ChanError::Io(format!(
                "syncing the temporary of sidecar record {rel}: {error}"
            )));
        }
        // Held until the record is read back, as a creation holds its own.
        let pin = match tmp.pin() {
            Ok(pin) => pin,
            Err(error) => return Outcome::NotDone(failed(error, "pinning the temporary of")),
        };
        if let Err(error) = reach!(self.root(), rel, SwapReread) {
            return Outcome::NotDone(failed(error, "reading"));
        }
        // The handle lives in the closure alone: it is closed before the
        // rename, which a file still open at the name can refuse.
        let holds_prior = open_regular(&parent, leaf, rel).and_then(|file| {
            let Some(mut file) = file else {
                return Ok(false);
            };
            // One byte past the bytes expected tells a longer file apart
            // without reading more of it.
            let bound = u64::try_from(prior.len())
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            let mut read = Vec::new();
            io::Read::read_to_end(&mut io::Read::take(&mut file, bound), &mut read)
                .map_err(|error| failed(error, "reading"))?;
            Ok(read == prior)
        });
        match holds_prior {
            Ok(true) => {}
            Ok(false) => {
                return Outcome::NotDone(ChanError::WriteConflict {
                    current_mtime_ns: None,
                })
            }
            Err(error) => return Outcome::NotDone(error),
        }
        if let Err(error) =
            reach!(self.root(), rel, SwapRename).and_then(|()| fs_ops::publish_cache(tmp, leaf))
        {
            return Outcome::Unknown(failed(error, "replacing"));
        }
        if let Err(error) = reach!(self.root(), rel, SwapDirSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_observed(&parent))
        {
            return Outcome::Unknown(ChanError::Io(format!(
                "syncing the directory of sidecar record {rel}: {error}"
            )));
        }
        if let Err(error) = reach!(self.root(), rel, SwapClimbSync) {
            return Outcome::Unknown(failed(error, "syncing the directories above"));
        }
        #[cfg(unix)]
        {
            let top = self.fs.climb_top();
            let climbed = fs_ops::sync_climb_to(&parent, top, &path)
                .and_then(|synced| fs_ops::climb_still_meets(&parent, top, &synced, &path));
            if let Err(error) = climbed {
                return Outcome::Unknown(error);
            }
        }
        if let Err(error) = reach!(self.root(), rel, SwapEnd) {
            return Outcome::Unknown(failed(error, "reading back"));
        }
        if !self.stands(&dirs, &parent) {
            return Outcome::Unknown(moved_away(rel));
        }
        match read_written(&parent, leaf, rel, next, &pin) {
            Ok(Some(file)) => Outcome::Done(file),
            Ok(None) => Outcome::Unknown(ChanError::Io(format!(
                "sidecar record {rel} does not hold the bytes its replacement gave its name"
            ))),
            Err(error) => Outcome::Unknown(error),
        }
    }

    /// Set the regular file `from` names aside by a verified copy at `to`,
    /// leaving `from` where it is, and answer the store-relative name the
    /// copy has. A caller that sets a file aside removes `from` afterwards,
    /// by [`remove_reported`](Self::remove_reported), and only once this is
    /// `Done`; that removal goes by name, so a source another program put at
    /// `from` since the copy read it is removed unseen.
    ///
    /// The source is reached by the walk that follows no link and opened as
    /// [`read_strict`](Self::read_strict) opens a file. Its bytes are
    /// streamed, never held whole, with no bound on their size. The copy
    /// takes the first free name of `to`, `to~2`, `to~3` and so on, each
    /// tried by an exclusive create relative to its directory's handle once
    /// the making walk has anchored the directories on the way, so a name
    /// that holds anything is skipped, never opened, replaced or taken for
    /// the copy. Where the file system refuses the leaf of `to~N` as too
    /// long, the Nth name is `to` with `~N` after its second component
    /// instead (`unusable/documents/x.md.json` becomes
    /// `unusable/documents~2/x.md.json`), tried the same way: its leaf is
    /// the leaf of `to`, so a source of that leaf, which the file system
    /// holds, finds a new name however long its leaf is. In this order: the
    /// source's stat is taken through its handle; its bytes are streamed
    /// into the new file and hashed
    /// (SHA-256); the stat is taken again through the same handle and must
    /// equal the first in length, modification time and change time, and
    /// the bytes streamed must be that length, else the source was written
    /// during the copy; the file is synced, then its directory; then the
    /// copy is read back through a new open of its name, which must be the
    /// file the create made, hold the same length and hash, and still be at
    /// its name, unchanged, when the read ends; and the path of its
    /// directory, walked again without following a link, must still name
    /// the directory the copy was created in.
    ///
    /// The store remembers each copy of its own that was `Done`. A call
    /// whose source holds, unwritten while it is hashed, exactly the bytes
    /// of such a copy of the same `from`, whose name still holds that very
    /// file unchanged, answers `Done` with that name and copies nothing. A
    /// file merely found at a name, whatever it holds, proves nothing: its
    /// bytes may be in the page cache alone.
    ///
    /// `Done`: all of it returned success. `SourceAbsent`: the look at the
    /// source's own name, or the open after it, found nothing there, or the
    /// file system refuses that name as too long, or the walk found a
    /// directory on the way absent; nothing was made, and this
    /// is the only answer that says the source needs no copy. `NotDone`:
    /// any other failure before an exclusive create succeeded, the making
    /// walk's and the create's own included, whatever their error's kind;
    /// anything but a regular file at the source's name is
    /// `ChanError::SpecialFile`, left where it is. `Unknown`: anything else.
    /// An attempt that fails after its create removes the file it made, but
    /// only while the name still holds the node its handle created.
    pub fn copy_aside(&self, from: &str, to: &str) -> CopyAside {
        let (from_path, to_path) = match (fs_ops::validate_rel(from), fs_ops::validate_rel(to)) {
            (Ok(from_path), Ok(to_path)) => (from_path, to_path),
            (Err(error), _) | (_, Err(error)) => return CopyAside::NotDone(error),
        };
        let mut file = match self.open_source(from, &from_path) {
            Ok(Some(file)) => file,
            Ok(None) => return CopyAside::SourceAbsent,
            Err(error) => return CopyAside::NotDone(error),
        };
        let mut buf = vec![0; COPY_CHUNK];
        if let Some(kept) = self.kept_copy(from, &mut file, &mut buf) {
            return CopyAside::Done(kept);
        }
        let first = match io::Seek::rewind(&mut file).and_then(|()| marks_of(&file)) {
            Ok(first) => first,
            Err(error) => {
                return CopyAside::NotDone(ChanError::io_with_context(
                    error,
                    format!("reading sidecar record {from}"),
                ))
            }
        };
        let source = Source {
            rel: from,
            file,
            first,
        };
        self.copy_new(source, &to_path, &mut buf).into()
    }

    /// Open the regular file `from` names, at the validated `path`, for a
    /// copy: its directory reached by the walk that follows no link, then
    /// [`open_regular`]. `Ok(None)` is a source found absent at its own name
    /// or under a directory on the way that is absent.
    fn open_source(&self, from: &str, path: &Path) -> Result<Option<cap_std::fs::File>> {
        let (dirs, leaf) = split_leaf(path)?;
        match self.walk_existing(&dirs)? {
            Reach::Whole { dir, .. } => open_regular(&dir, leaf, from),
            Reach::Short { .. } => Ok(None),
        }
    }

    /// The name of a copy this store made of `from` that was `Done`, holds
    /// exactly the bytes `file` holds and is still at its name, unchanged
    /// since its read-back ended. The bytes are hashed through `file`, and
    /// they count only when the file was not written while they were read.
    /// `None` when there is no such copy or when it cannot be told, after
    /// which the caller copies again.
    fn kept_copy(
        &self,
        from: &str,
        file: &mut cap_std::fs::File,
        buf: &mut [u8],
    ) -> Option<String> {
        let first = marks_of(file).ok()?;
        let candidates: Vec<Copied> = self
            .copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|copied| copied.from == from && copied.content.len == first.len)
            .cloned()
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let content = stream_hashed(file, buf, |_| Ok(())).ok()?;
        if content.len != first.len || marks_of(file).ok()? != first {
            return None;
        }
        candidates
            .into_iter()
            .find(|copied| copied.content == content && self.still_holds(copied))
            .map(|copied| copied.to)
    }

    /// Whether the name of `copied` holds, as a look that follows no link
    /// sees it, the very file the copy made, unchanged since its read-back
    /// ended: the same node, length, modification time and change time.
    fn still_holds(&self, copied: &Copied) -> bool {
        let Ok(path) = fs_ops::validate_rel(&copied.to) else {
            return false;
        };
        let Ok((dirs, leaf)) = split_leaf(&path) else {
            return false;
        };
        let Ok(Reach::Whole { dir, .. }) = self.walk_existing(&dirs) else {
            return false;
        };
        matches!(file_identity::file_at(&dir, leaf), Ok(Some(now)) if now == copied.file)
    }

    /// Make a new copy of `source` at the first free name of the validated
    /// `to`, as [`copy_aside`](Self::copy_aside) describes, and remember it
    /// when it is `Done`.
    fn copy_new(&self, mut source: Source<'_>, to: &Path, buf: &mut [u8]) -> Outcome<String> {
        let created = split_leaf(to).and_then(|(dirs, leaf)| self.create_free(&dirs, leaf));
        let Free {
            parent,
            dirs,
            rel,
            name,
            file,
        } = match created {
            Ok(created) => created,
            Err(error) => return Outcome::NotDone(error),
        };
        let dest = cap_std::fs::File::from_std(file);
        let node = match file_identity::node_of(&dest) {
            Ok(node) => node,
            // Without its node the file cannot be told from another
            // writer's at its name, so it stays.
            Err(error) => {
                return Outcome::Unknown(ChanError::io_with_context(
                    error,
                    format!("looking at the copy {rel}"),
                ))
            }
        };
        let made = Made {
            parent,
            rel,
            name,
            node,
        };
        let filled = self
            .fill_copy(&mut source, &made, dest, buf)
            .and_then(|filled| {
                let dirs: Vec<&OsStr> = dirs.iter().map(OsString::as_os_str).collect();
                if self.still_named(&dirs, &made.parent) {
                    Ok(filled)
                } else {
                    Err(moved_away(&made.rel))
                }
            });
        match filled {
            Ok((content, file)) => {
                self.copies
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(Copied {
                        from: source.rel.to_string(),
                        to: made.rel.clone(),
                        content,
                        file,
                    });
                Outcome::Done(made.rel)
            }
            Err(error) => {
                made.discard();
                Outcome::Unknown(error)
            }
        }
    }

    /// Create, exclusively and without following a link, the first free
    /// name of a copy at the store-relative directories `dirs` and leaf
    /// `leaf`, each in its directory's handle once the making walk has
    /// anchored the directories on the way: `leaf` in `dirs`, then the Nth
    /// name for N from 2, which is `leaf~N` in `dirs` where the file system
    /// takes that leaf and, where it refuses it as too long
    /// (`ErrorKind::InvalidFilename`, as a look at a name it refuses
    /// answers), `leaf` itself in `dirs` with `~N` after their second
    /// component ([`numbered_kind_dirs`]). A name that holds anything fails its
    /// create and is skipped. Answers where the file was made; an error means
    /// no file was created.
    fn create_free(&self, dirs: &[&OsStr], leaf: &OsStr) -> Result<Free> {
        let (parent, dir_rel) = self.walk_making(dirs)?;
        for n in 1..=COPY_NAMES_MAX {
            let mut name = leaf.to_os_string();
            if n > 1 {
                name.push(format!("~{n}"));
            }
            let rel = child_rel(&dir_rel, &name);
            match reach!(self.root(), &rel, CopyCreate).and_then(|()| create_new(&parent, &name)) {
                Ok(file) => {
                    return Ok(Free {
                        parent,
                        dirs: dirs.iter().map(|dir| dir.to_os_string()).collect(),
                        rel,
                        name,
                        file,
                    })
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) if n > 1 && error.kind() == io::ErrorKind::InvalidFilename => {}
                Err(error) => {
                    return Err(ChanError::io_with_context(
                        error,
                        format!("creating the copy {rel}"),
                    ))
                }
            }
            let Some(other) = numbered_kind_dirs(dirs, n) else {
                return Err(ChanError::Io(format!(
                    "no free name for a copy at {}: {rel} is too long and it has no second \
                     directory to number",
                    child_rel(&dir_rel, leaf)
                )));
            };
            let walked: Vec<&OsStr> = other.iter().map(OsString::as_os_str).collect();
            let (other_parent, other_rel) = self.walk_making(&walked)?;
            let rel = child_rel(&other_rel, leaf);
            match reach!(self.root(), &rel, CopyCreate)
                .and_then(|()| create_new(&other_parent, leaf))
            {
                Ok(file) => {
                    return Ok(Free {
                        parent: other_parent,
                        dirs: other,
                        rel,
                        name: leaf.to_os_string(),
                        file,
                    })
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(ChanError::io_with_context(
                        error,
                        format!("creating the copy {rel}"),
                    ))
                }
            }
        }
        Err(ChanError::Io(format!(
            "no free name for a copy at {}",
            child_rel(&dir_rel, leaf)
        )))
    }

    /// The stages of a copy after its exclusive create made `made`, whose
    /// handle `dest` is closed once the file is synced: stream, stat the
    /// source again, sync the file and its directory, read back. Answers
    /// what was copied and the copy as a look at its name saw it when the
    /// read-back ended.
    fn fill_copy(
        &self,
        source: &mut Source<'_>,
        made: &Made,
        mut dest: cap_std::fs::File,
        buf: &mut [u8],
    ) -> Result<(Content, file_identity::FileId)> {
        let (from, rel) = (source.rel, made.rel.as_str());
        let failed = |error: io::Error, doing: &str| {
            ChanError::io_with_context(error, format!("{doing} the copy {rel} of {from}"))
        };
        let content = stream_hashed(&mut source.file, buf, |chunk| {
            reach!(self.root(), rel, CopyWrite)?;
            io::Write::write_all(&mut dest, chunk)
        })
        .map_err(|error| failed(error, "writing"))?;
        let second = reach!(self.root(), from, CopySourceStat)
            .and_then(|()| marks_of(&source.file))
            .map_err(|error| failed(error, "taking the source's stat for"))?;
        if second != source.first || content.len != source.first.len {
            return Err(ChanError::Io(format!(
                "sidecar record {from} was written while it was copied to {rel}"
            )));
        }
        reach!(self.root(), rel, CopyFileSync)
            .and_then(|()| dest.sync_all())
            .map_err(|error| failed(error, "syncing"))?;
        drop(dest);
        reach!(self.root(), rel, CopyDirSync)
            .map_err(ChanError::from)
            .and_then(|()| fs_ops::sync_dir_handle(&made.parent))
            .map_err(|error| {
                ChanError::Io(format!("syncing the directory of the copy {rel}: {error}"))
            })?;
        reach!(self.root(), rel, CopyReadBack).map_err(|error| failed(error, "reading back"))?;
        let file = read_back(made, content, buf)?;
        Ok((content, file))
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
        /// A strict read's look at its file's own name, before anything is
        /// opened, named by the file. A failure here is the look's own.
        ReadLook,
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
        /// A copy's exclusive create, named by the name it tries: `to`,
        /// then `to~2` and so on, each tried name a stage of its own.
        CopyCreate,
        /// A copy's write of one chunk of its source's bytes, named by the
        /// copy. A failure here issues no write of that chunk.
        CopyWrite,
        /// A copy's second stat of its source, through the source's handle,
        /// named by the source.
        CopySourceStat,
        /// A copy's sync of its file, named by the copy.
        CopyFileSync,
        /// A copy's sync of its file's directory, named by the copy.
        CopyDirSync,
        /// A copy's read-back of its file through a new open of its name,
        /// named by the copy.
        CopyReadBack,
        /// A record publication's start, its directories anchored and
        /// nothing of the record written yet, named by the record. A failure
        /// here writes nothing.
        PublishStart,
        /// A record publication's end: the writer answered success, the
        /// record renamed over its name and its directory synced, named by
        /// the record, before the look that its directory is still at its
        /// name. A failure here is a failure after the rename.
        PublishEnd,
        /// Before the exclusive create of a cache temporary.
        CacheStart,
        /// The temporary holds all bytes. The final checks and rename follow.
        CacheRename,
        /// The replacing rename succeeded, before the directory recheck.
        CacheEnd,
        /// A proof's read of a record through one handle of its name, named
        /// by the record. A failure here reads nothing and proves nothing.
        ProveRead,
        /// A proof's sync of a record's file through the handle that read
        /// it, named by the record.
        ProveFileSync,
        /// A proof's sync of its records' directory, named by the directory.
        ProveDirSync,
        /// A proof's sync of the directories above its records' own, up to
        /// the store's root, named by the records' directory.
        ProveClimbSync,
        /// A proof's end for a record, its file and directories synced and
        /// its name not yet looked at again, named by the record.
        ProveEnd,
        /// An exclusive creation's sync of its temporary, every byte written
        /// and the record's name not yet given, named by the record. A
        /// failure here gives no name.
        NewTempSync,
        /// An exclusive creation's call that gives its temporary the
        /// record's name where nothing has it, named by the record.
        NewPublish,
        /// An exclusive creation's sync of the record's directory, named by
        /// the record.
        NewDirSync,
        /// An exclusive creation's sync of the directories above the
        /// record's own, up to the store's root, named by the record.
        NewClimbSync,
        /// An exclusive creation's end, the record and its directories
        /// synced and its name not yet read back, named by the record.
        NewEnd,
        /// A checked removal's read of what its name holds, before anything
        /// is removed, named by the record. A failure here removes nothing;
        /// the read's and the removal's own stages follow.
        DropReread,
        /// A checked replacement's sync of its temporary, every byte of the
        /// new record written and the name not yet read, named by the
        /// record. A failure here replaces nothing.
        SwapTempSync,
        /// A checked replacement's read of what its name holds, through one
        /// handle, before anything is replaced, named by the record. A
        /// failure here replaces nothing.
        SwapReread,
        /// A checked replacement's rename of its temporary over the
        /// record's name, the handle that read the name closed, named by
        /// the record.
        SwapRename,
        /// A checked replacement's sync of the record's directory, named by
        /// the record.
        SwapDirSync,
        /// A checked replacement's sync of the directories above the
        /// record's own, up to the store's root, named by the record.
        SwapClimbSync,
        /// A checked replacement's end, the record and its directories
        /// synced and its name not yet read back, named by the record.
        SwapEnd,
        /// An entry's rename to a name that holds nothing, by the call that
        /// refuses an existing name, named by the entry's name before it.
        /// A failure here renames nothing.
        TreeRename,
        /// A rename's sync of the directory the entry left, named by the
        /// entry's name before it.
        TreeFromSync,
        /// A rename's sync of the directory the entry entered, named by the
        /// entry's new name.
        TreeToSync,
        /// A rename's end, both directories synced and the two names not
        /// yet looked at again, named by the entry's new name.
        TreeEnd,
        /// A barrier's first look at a name, where a rename would have put
        /// an entry or emptied it, named by that name. A failure here syncs
        /// nothing.
        PlacedLook,
        /// A barrier's sync of the regular file found in place, through one
        /// handle of it, named by the file (on Unix only).
        PlacedFileSync,
        /// A barrier's sync of the directory of a name it looked at, named
        /// by that directory: the name's own, or the deepest that exists
        /// where one on the way is absent; each directory once.
        PlacedSync,
        /// A barrier's second look at a name, every directory synced, named
        /// by that name.
        PlacedEnd,
        /// The removal of an empty directory of the tree at a move's
        /// destination, every directory in it removed, named by that
        /// directory. A failure here removes nothing.
        PruneRemove,
        /// The sync of the directory an empty directory was removed from,
        /// named by the directory synced.
        PruneSync,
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
        let store = SidecarStore::open(dir.path().join("records"), dir.path(), 1 << 20).unwrap();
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

    /// A name the file system refuses as too long holds no file and can hold
    /// none: a strict read finds it absent, its removal has nothing to
    /// remove and is done, a copy of it finds its source absent, and a
    /// creation at it is not done. A directory on the way with such a name
    /// is an error, never an absence.
    #[test]
    fn a_name_too_long_for_the_file_system_holds_no_file() {
        let (dir, store) = store();
        write(&store, "v1/documents/a.md.json", b"{}");
        let long = format!("v1/documents/{}.journal", "n".repeat(248));
        let looked = std::fs::symlink_metadata(dir.path().join("records").join(&long));
        assert!(
            matches!(&looked, Err(error) if error.kind() == io::ErrorKind::InvalidFilename),
            "{looked:?}"
        );
        let read = store.read_strict(&long, 1024);
        assert!(
            matches!(read, Ok(StrictRead::Absent)),
            "a strict read finds it absent: {read:?}"
        );
        let removed = store.remove_reported(&long);
        assert!(
            matches!(removed, Outcome::Done(())),
            "its removal is done: {removed:?}"
        );
        let copied = store.copy_aside(&long, "unusable/documents/a.md.journal");
        assert!(
            matches!(copied, CopyAside::SourceAbsent),
            "a copy finds its source absent: {copied:?}"
        );
        let created = store.create_exclusive(&long, b"journal");
        assert!(matches!(created, Outcome::NotDone(_)), "{created:?}");

        let deep = format!("v1/{}/a.md.journal", "d".repeat(256));
        let read = store.read_strict(&deep, 1024);
        assert!(read.is_err(), "{read:?}");
        let removed = store.remove_reported(&deep);
        assert!(matches!(removed, Outcome::NotDone(_)), "{removed:?}");
        let copied = store.copy_aside(&deep, "unusable/documents/a.md.journal");
        assert!(matches!(copied, CopyAside::NotDone(_)), "{copied:?}");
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
            let (writer, cache_rel) = (Arc::clone(&store), rel.clone());
            let cached = bounded(move || writer.replace_cache(&cache_rel, b"mine"));
            assert!(
                matches!(cached, Outcome::NotDone(ChanError::SpecialFile { .. })),
                "{name}: {cached:?}"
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

    /// A document whose name begins as the atomic writer's temporaries do,
    /// and one in a folder named as one of them, have records like any
    /// other: the listing finds the record, its journal and the record in
    /// the folder, and the guard holds a wipe back over each.
    #[test]
    fn records_named_with_the_writers_prefix_are_listed_and_hold_a_wipe_back() {
        let (_dir, store) = store();
        let record = "v1/documents/.chan-write-notes.md.json";
        let journal = "v1/documents/.chan-write-notes.md.journal";
        let nested = "v1/documents/.chan-write-1-0000000000000000/a.md.json";
        done(publish(&store, record, b"{}"));
        drop(done(store.create_exclusive(journal, &whole_journal())));
        done(publish(&store, nested, b"{}"));
        let expected = sorted(vec![
            record.to_string(),
            journal.to_string(),
            nested.to_string(),
        ]);
        let listing = store.list("v1/documents").unwrap();
        assert_eq!(
            sorted(listing.records),
            expected,
            "the listing holds each file"
        );
        assert_eq!(
            refusal(&store).0,
            expected,
            "the guard holds a wipe back over each file"
        );
    }

    /// Temporaries the atomic writer made and left in the store, of either
    /// shape it gives them, are no records: the listing skips them and they
    /// hold no wipe back.
    #[cfg(unix)]
    #[test]
    fn temporaries_the_writer_left_are_not_listed_and_hold_nothing_back() {
        use crate::fs_ops::{AtomicWriteDestination, AtomicWriteTemp};
        let (_dir, store) = store();
        let documents = store.root().join("v1/documents");
        std::fs::create_dir_all(&documents).unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(&documents, cap_std::ambient_authority()).unwrap();
        crate::fs_ops::claim_hidden(&dir).unwrap();
        // Forgotten, as a kill would leave it: its drop would remove it.
        std::mem::forget(AtomicWriteTemp::new(&dir, AtomicWriteDestination::Replace).unwrap());
        let left: Vec<String> = std::fs::read_dir(&documents)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(
            left.iter().any(|name| name.starts_with(".chan-write-new-"))
                && left
                    .iter()
                    .any(|name| !name.starts_with(".chan-write-new-")),
            "{left:?}"
        );
        let listing = store.list("v1/documents").unwrap();
        assert_eq!(listing.records, Vec::<String>::new(), "{left:?}");
        assert!(listing.unreadable.is_empty());
        let guard = refuse_over_unsaved_text(store.root(), None);
        assert!(guard.is_ok(), "{guard:?}");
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

    const FROM: &str = "v1/documents/a.md.json";
    const TO: &str = "unusable/documents/a.md.json";

    /// The name a copy at `TO` takes when `n - 1` names before it are taken.
    fn numbered(n: u32) -> String {
        format!("{TO}~{n}")
    }

    /// The name a copy aside answers when it is `Done`.
    fn copy_name(answer: CopyAside) -> String {
        match answer {
            CopyAside::Done(name) => name,
            other => panic!("not done: {other:?}"),
        }
    }

    /// A copy aside of a record is done: the copy holds its bytes, the
    /// record stays at its name, the directories on the way are anchored
    /// before the create, and the file is synced before its directory and
    /// before the read-back.
    #[test]
    fn a_copy_aside_anchors_its_directories_then_creates_syncs_and_reads_back() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        let (seen, _watching) = watch(&store, nothing);
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        assert_eq!(
            seen.take(),
            vec![
                at("unusable", Stage::WalkMkdir),
                at("", Stage::WalkSync),
                at("unusable/documents", Stage::WalkMkdir),
                at("unusable", Stage::WalkSync),
                at(TO, Stage::CopyCreate),
                at(TO, Stage::CopyWrite),
                at(FROM, Stage::CopySourceStat),
                at(TO, Stage::CopyFileSync),
                at(TO, Stage::CopyDirSync),
                at(TO, Stage::CopyReadBack),
            ]
        );
        assert_eq!(std::fs::read(records.join(TO)).unwrap(), b"record");
        assert_eq!(std::fs::read(records.join(FROM)).unwrap(), b"record");
    }

    /// A copy whose read-back fails, or reads other bytes than were copied,
    /// is unknown: the record stays at its name and the file the attempt
    /// made is gone.
    #[test]
    fn a_copy_whose_read_back_fails_or_differs_is_unknown_and_leaves_no_file() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        for change in [false, true] {
            let copy = records.join(TO);
            let (seen, _watching) = watch(&store, move |rel, stage| {
                if rel != TO || stage != Stage::CopyReadBack {
                    return Ok(());
                }
                if change {
                    std::fs::write(&copy, b"RECORD")
                } else {
                    Err(io::Error::other("injected failure"))
                }
            });
            let copied = store.copy_aside(FROM, TO);
            assert!(
                matches!(copied, CopyAside::Unknown(_)),
                "{change}: {copied:?}"
            );
            assert!(seen.take().contains(&at(TO, Stage::CopyReadBack)));
            assert_eq!(std::fs::read(records.join(FROM)).unwrap(), b"record");
            assert!(!records.join(TO).exists(), "{change}");
            assert!(store.list("unusable").unwrap().records.is_empty());
        }
    }

    /// A record written during its copy, appended to or written again
    /// shorter, is not copied: the attempt is unknown and removes the file
    /// it made, and the record keeps what was written to it.
    #[test]
    fn a_copy_of_a_record_written_during_it_is_not_done() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        for rewrite in [false, true] {
            write(&store, FROM, b"record");
            let source = records.join(FROM);
            let once = std::sync::atomic::AtomicBool::new(true);
            let (seen, _watching) = watch(&store, move |_, stage| {
                if stage != Stage::CopyWrite
                    || !once.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Ok(());
                }
                if rewrite {
                    std::fs::write(&source, b"rec")
                } else {
                    let mut file = std::fs::OpenOptions::new().append(true).open(&source)?;
                    io::Write::write_all(&mut file, b" and more")
                }
            });
            let copied = store.copy_aside(FROM, TO);
            assert!(
                matches!(copied, CopyAside::Unknown(_)),
                "{rewrite}: {copied:?}"
            );
            assert!(seen.take().contains(&at(FROM, Stage::CopySourceStat)));
            assert!(!records.join(TO).exists(), "{rewrite}");
            let written: &[u8] = if rewrite { b"rec" } else { b"record and more" };
            assert_eq!(std::fs::read(records.join(FROM)).unwrap(), written);
        }
    }

    /// A file of the record's bytes found at the first free name is not
    /// taken for its copy: the copy is made at the next name and answered,
    /// every file found there is left as it was, and a second call answers
    /// the copy the store made.
    #[test]
    fn a_copy_skips_a_found_file_of_its_bytes_and_answers_its_own() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        std::fs::create_dir_all(records.join("unusable/documents")).unwrap();
        let (theirs, found) = (records.join(TO), records.join(numbered(2)));
        std::fs::write(&theirs, b"theirs").unwrap();
        std::fs::write(&found, b"record").unwrap();
        let found_before = std::fs::symlink_metadata(&found).unwrap();
        let untouched = || {
            assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs");
            assert_eq!(std::fs::read(&found).unwrap(), b"record");
            let found_now = std::fs::symlink_metadata(&found).unwrap();
            assert_eq!(
                found_now.modified().unwrap(),
                found_before.modified().unwrap()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                assert_eq!(found_now.ino(), found_before.ino());
            }
        };
        let (seen, _watching) = watch(&store, nothing);
        let copied = store.copy_aside(FROM, TO);
        untouched();
        assert_eq!(copy_name(copied), numbered(3));
        let creates: Vec<_> = seen
            .take()
            .into_iter()
            .filter(|(_, stage)| *stage == Stage::CopyCreate)
            .collect();
        assert_eq!(
            creates,
            vec![
                at(TO, Stage::CopyCreate),
                at(&numbered(2), Stage::CopyCreate),
                at(&numbered(3), Stage::CopyCreate),
            ]
        );
        assert_eq!(std::fs::read(records.join(numbered(3))).unwrap(), b"record");
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), numbered(3));
        assert_eq!(seen.take(), Vec::new());
        untouched();
    }

    /// A copy that fails at a write or at its file's sync is unknown and
    /// removes the file it made, the record left at its name.
    #[test]
    fn a_copy_that_fails_after_its_create_removes_the_file_it_made() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        for stage in [Stage::CopyWrite, Stage::CopyFileSync] {
            let (seen, _watching) = watch(&store, fail_at(TO, stage));
            let copied = store.copy_aside(FROM, TO);
            assert!(
                matches!(copied, CopyAside::Unknown(_)),
                "{stage:?}: {copied:?}"
            );
            assert!(seen.take().contains(&at(TO, stage)), "{stage:?}");
            assert!(!records.join(TO).exists(), "{stage:?}");
            assert_eq!(std::fs::read(records.join(FROM)).unwrap(), b"record");
        }
    }

    /// Another file renamed over a copy's name as the copy fails, at a
    /// write or at its file's sync, is left: the attempt removes only the
    /// node it created.
    #[cfg(unix)]
    #[test]
    fn a_failed_copy_leaves_another_file_renamed_over_its_name() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        for stage in [Stage::CopyWrite, Stage::CopyFileSync] {
            let theirs = dir.path().join("theirs");
            std::fs::write(&theirs, b"theirs").unwrap();
            let (from, to) = (theirs, records.join(TO));
            let (seen, _watching) = watch(&store, move |rel, reached| {
                if rel == TO && reached == stage {
                    std::fs::rename(&from, &to)?;
                    return Err(io::Error::other("injected failure"));
                }
                Ok(())
            });
            let copied = store.copy_aside(FROM, TO);
            assert!(
                matches!(copied, CopyAside::Unknown(_)),
                "{stage:?}: {copied:?}"
            );
            assert!(seen.take().contains(&at(TO, stage)), "{stage:?}");
            assert_eq!(
                std::fs::read(records.join(TO)).ok().as_deref(),
                Some(&b"theirs"[..]),
                "{stage:?}"
            );
            std::fs::remove_file(records.join(TO)).unwrap();
        }
    }

    /// A second copy aside of the same bytes copies nothing and answers the
    /// copy the store made. It copies again once that copy is gone from its
    /// name, or once the record's bytes changed, to a new name; and a second
    /// store over the same directory, which made no copy, copies again.
    #[test]
    fn a_copy_aside_answers_only_a_copy_this_store_made_that_is_still_there() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        let (seen, _watching) = watch(&store, nothing);
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        assert_eq!(seen.take(), Vec::new());

        std::fs::remove_file(records.join(TO)).unwrap();
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        assert!(seen.take().contains(&at(TO, Stage::CopyCreate)));
        assert_eq!(std::fs::read(records.join(TO)).unwrap(), b"record");

        write(&store, FROM, b"RECORD");
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), numbered(2));
        assert!(seen.take().contains(&at(&numbered(2), Stage::CopyCreate)));
        assert_eq!(std::fs::read(records.join(numbered(2))).unwrap(), b"RECORD");
        assert_eq!(std::fs::read(records.join(TO)).unwrap(), b"record");
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), numbered(2));
        assert_eq!(seen.take(), Vec::new());

        let again = SidecarStore::open(records.clone(), dir.path(), 1 << 20).unwrap();
        assert_eq!(copy_name(again.copy_aside(FROM, TO)), numbered(3));
        assert!(seen.take().contains(&at(&numbered(3), Stage::CopyCreate)));
        assert_eq!(std::fs::read(records.join(numbered(3))).unwrap(), b"RECORD");
    }

    /// A file's bytes and its modification time, for telling that a copy
    /// stayed as it was.
    fn as_it_is(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
        let bytes = std::fs::read(path).unwrap();
        let modified = std::fs::symlink_metadata(path).unwrap().modified().unwrap();
        (bytes, modified)
    }

    /// A record and a journal whose own leaf is at the file system's name
    /// limit, 255 bytes, with the store-relative name of each.
    fn at_the_name_limit() -> [String; 2] {
        [
            format!("{}.md.json", "r".repeat(247)),
            format!("{}.md.journal", "j".repeat(244)),
        ]
    }

    /// A copy whose leaf is at the file system's name limit has a first
    /// name that fits and no `~2`. Copied again by a store that made no copy
    /// (as after a kill between the copy and the source's removal), its
    /// second name is the same leaf under `unusable/documents~2` in place of
    /// `unusable/documents`, and the first copy stays as it was: so for a
    /// record and for a journal.
    #[test]
    fn a_copy_whose_numbered_leaf_is_too_long_takes_the_numbered_kind_directory() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        let mut firsts = Vec::new();
        for leaf in at_the_name_limit() {
            let (from, to) = (
                format!("v1/documents/{leaf}"),
                format!("unusable/documents/{leaf}"),
            );
            write(&store, &from, leaf.as_bytes());
            assert_eq!(copy_name(store.copy_aside(&from, &to)), to);
            let looked = std::fs::symlink_metadata(records.join(format!("{to}~2")));
            assert!(
                matches!(&looked, Err(error) if error.kind() == io::ErrorKind::InvalidFilename),
                "{leaf}: its leaf with ~2 is too long: {looked:?}"
            );
            firsts.push((from, to.clone(), as_it_is(&records.join(&to))));
        }

        let again = SidecarStore::open(records.clone(), dir.path(), 1 << 20).unwrap();
        let copied: Vec<String> = firsts
            .iter()
            .map(|(from, to, _)| match again.copy_aside(from, to) {
                CopyAside::Done(name) => name,
                other => format!("{other:?}"),
            })
            .collect();

        let others: Vec<String> = at_the_name_limit()
            .iter()
            .map(|leaf| format!("unusable/documents~2/{leaf}"))
            .collect();
        assert_eq!(copied, others, "each copy is done at its second name");
        for ((from, to, first), other) in firsts.iter().zip(&others) {
            assert_eq!(
                std::fs::read(records.join(other)).unwrap(),
                std::fs::read(records.join(from)).unwrap(),
                "{other}: the second copy holds the source"
            );
            assert_eq!(
                as_it_is(&records.join(to)),
                *first,
                "{to}: the first copy stays as it was"
            );
        }
    }

    /// The spellings of a set-aside kind's directory: a number is read only
    /// as a copy writes one, decimal, with no leading zero, 2 or more, so
    /// no other name is taken for a numbered copy's; the kind itself is not
    /// checked.
    #[test]
    fn a_numbered_kind_directory_is_read_only_as_a_copy_spells_it() {
        let read = in_set_aside;
        // Every number a copy can write reads as that number, past one digit
        // and up to the bound on a copy's names, so its document is told.
        assert_eq!(
            read("unusable/documents~2/a.md.json"),
            Some(("documents", "a.md.json", 2))
        );
        assert_eq!(
            read("unusable/documents~10/a.md.json"),
            Some(("documents", "a.md.json", 10))
        );
        assert_eq!(
            read("unusable/documents~10000/a.md.json"),
            Some(("documents", "a.md.json", 10_000))
        );
        // Past that bound no copy is made, and reading one there as its
        // document's copy still names it under that document.
        assert_eq!(
            read("unusable/documents~10001/a.md.json"),
            Some(("documents", "a.md.json", 10_001))
        );
        // No copy writes these: none is taken for a numbered copy, and the
        // wipe guard, whose listing holds every file under `unusable/`, still
        // counts each.
        for other in [
            "unusable/documents~0/a.md.json",
            "unusable/documents~1/a.md.json",
            "unusable/documents~01/a.md.json",
            "unusable/documents~/a.md.json",
            "unusable/documents~x/a.md.json",
            "unusable/documents~2~3/a.md.json",
            "unusable/documents~99999999999999999999999/a.md.json",
        ] {
            assert_eq!(read(other), None, "{other}");
        }
        // The kind is not checked: a caller compares it with its own, so a
        // name that is no kind matches none.
        assert_eq!(
            read("unusable/notes~2/a.md.json"),
            Some(("notes", "a.md.json", 2))
        );
        assert_eq!(read("unusable/a.md.json"), Some(("a.md.json", "", 1)));
        // Outside `unusable/`, and `unusable/` itself, is no set-aside file.
        assert_eq!(read("unusable/"), None);
        assert_eq!(read("v1/documents/a.md.json"), None);
        assert_eq!(read("unusable~2/documents/a.md.json"), None);
    }

    /// A copy whose leaf has room for `~N` takes `to~2` as its second name,
    /// never the numbered kind directory.
    #[test]
    fn a_copy_whose_numbered_leaf_fits_takes_it() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        let leaf = format!("{}.md.json", "s".repeat(92));
        assert_eq!(leaf.len(), 100);
        let (from, to) = (
            format!("v1/documents/{leaf}"),
            format!("unusable/documents/{leaf}"),
        );
        write(&store, &from, b"held");
        assert_eq!(copy_name(store.copy_aside(&from, &to)), to);
        let again = SidecarStore::open(records.clone(), dir.path(), 1 << 20).unwrap();
        assert_eq!(copy_name(again.copy_aside(&from, &to)), format!("{to}~2"));
        assert!(!records.join("unusable/documents~2").exists());
    }

    /// Where the numbered kind directory of a copy's second name holds a
    /// file at its leaf already, the copy goes on to the third name, and the
    /// file found there stays as it was.
    #[test]
    fn a_copys_numbered_kind_directory_already_taken_goes_on_to_the_next_number() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        let [leaf, _] = at_the_name_limit();
        let (from, to) = (
            format!("v1/documents/{leaf}"),
            format!("unusable/documents/{leaf}"),
        );
        write(&store, &from, b"held");
        assert_eq!(copy_name(store.copy_aside(&from, &to)), to);
        let taken = records.join(format!("unusable/documents~2/{leaf}"));
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        std::fs::write(&taken, b"earlier").unwrap();
        let found = as_it_is(&taken);

        let again = SidecarStore::open(records.clone(), dir.path(), 1 << 20).unwrap();
        let copied = again.copy_aside(&from, &to);

        assert_eq!(copy_name(copied), format!("unusable/documents~3/{leaf}"));
        assert_eq!(as_it_is(&taken), found, "the file found stays as it was");
    }

    /// A document's copies in a numbered documents directory hold a wipe
    /// back as those in `unusable/documents/` do, and the guard's words name
    /// the document once: beside a copy in `unusable/documents/`, and alone
    /// once that copy is removed.
    #[test]
    fn copies_in_a_numbered_kind_directory_hold_a_wipe_back_and_name_their_document_once() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        let [leaf, _] = at_the_name_limit();
        let (from, to) = (
            format!("v1/documents/{leaf}"),
            format!("unusable/documents/{leaf}"),
        );
        let document = leaf.trim_end_matches(".json");
        write(&store, &from, b"held");
        assert_eq!(copy_name(store.copy_aside(&from, &to)), to);
        let again = SidecarStore::open(records.clone(), dir.path(), 1 << 20).unwrap();
        let other = copy_name(again.copy_aside(&from, &to));
        assert_eq!(other, format!("unusable/documents~2/{leaf}"));
        again.remove(&from).unwrap();

        for (case, held) in [
            (
                "beside a copy in unusable/documents/",
                vec![to.clone(), other.clone()],
            ),
            ("alone", vec![other.clone()]),
        ] {
            if held.len() == 1 {
                std::fs::remove_file(records.join(&to)).unwrap();
            }
            let error = match refuse_over_unsaved_text(&records, None) {
                Err(error) => error,
                Ok(()) => panic!("{case}: the wipe is refused"),
            };
            let ChanError::UnsavedRecoveryText {
                records: listed, ..
            } = &error
            else {
                panic!("{case}: refused over unsaved text: {error:?}");
            };
            assert_eq!(*listed, held, "{case}: every copy holds the wipe back");
            let groups = group_held_files(listed);
            assert_eq!(groups.len(), 1, "{case}: one document: {groups:?}");
            assert_eq!(groups[0].files, held, "{case}: its files, by number");
            let text = error.to_string();
            assert_eq!(
                text.matches(document).count(),
                1,
                "{case}: the document is named once: {text}"
            );
        }
    }

    /// A copy aside of a record that is absent, under a directory that is
    /// absent or one that exists, is not done: it answers that its source is
    /// absent and makes nothing.
    #[test]
    fn a_copy_aside_of_an_absent_record_is_not_done_and_makes_nothing() {
        let (dir, store) = store();
        let copied = store.copy_aside(FROM, TO);
        assert!(matches!(copied, CopyAside::SourceAbsent), "{copied:?}");
        write(&store, "v1/documents/other.md.json", b"other");
        let copied = store.copy_aside(FROM, TO);
        assert!(matches!(copied, CopyAside::SourceAbsent), "{copied:?}");
        assert!(!dir.path().join("records/unusable").exists());
    }

    /// A symbolic link, a directory and a FIFO at a record's name are not
    /// copied: each is refused and left where it is, nothing is followed or
    /// made, and nothing blocks.
    #[cfg(unix)]
    #[test]
    fn a_link_a_directory_or_a_fifo_at_the_record_is_not_copied_and_left() {
        let (dir, store) = store();
        let store = Arc::new(store);
        let records = dir.path().join("records");
        let docs = records.join("v1/documents");
        write(&store, "v1/documents/target.md.json", b"target");
        std::os::unix::fs::symlink("target.md.json", docs.join("link.md.json")).unwrap();
        std::fs::create_dir(docs.join("dir.md.json")).unwrap();
        mkfifo(&docs.join("fifo.md.json"));
        for (name, expected) in [
            ("link.md.json", "symlink"),
            ("dir.md.json", "directory"),
            ("fifo.md.json", "fifo"),
        ] {
            let (copier, from) = (Arc::clone(&store), format!("v1/documents/{name}"));
            let copied = bounded(move || copier.copy_aside(&from, TO));
            assert!(
                matches!(&copied, CopyAside::NotDone(ChanError::SpecialFile { kind: found, .. }) if found == expected),
                "{name}: {copied:?}"
            );
            assert_eq!(kind(&docs.join(name)), expected, "{name} is left");
        }
        assert!(!records.join("unusable").exists());
        assert_eq!(
            std::fs::read(docs.join("target.md.json")).unwrap(),
            b"target"
        );
    }

    /// A copy whose exclusive create fails is not done and leaves nothing
    /// at the name.
    #[test]
    fn a_copy_whose_create_fails_is_not_done_and_leaves_nothing() {
        let (dir, store) = store();
        write(&store, FROM, b"record");
        let (seen, _watching) = watch(&store, fail_at(TO, Stage::CopyCreate));
        let copied = store.copy_aside(FROM, TO);
        assert!(matches!(copied, CopyAside::NotDone(_)), "{copied:?}");
        let seen = seen.take();
        assert!(seen.contains(&at(TO, Stage::CopyCreate)), "{seen:?}");
        assert!(!seen.contains(&at(TO, Stage::CopyWrite)), "{seen:?}");
        assert!(!dir.path().join("records").join(TO).exists());
        assert!(store.list("unusable").unwrap().records.is_empty());
    }

    /// A copy whose directory is gone when it creates its file is not done,
    /// and its source, which is there, is not absent: a not-found that comes
    /// from the copy's side never answers that the source needs no copy.
    #[cfg(unix)]
    #[test]
    fn a_copy_whose_directory_is_gone_at_its_create_is_not_done_and_its_source_not_absent() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (dir, store) = store();
        let records = dir.path().join("records");
        write(&store, FROM, b"record");
        let gone = records.join("unusable/documents");
        let removed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&removed);
        let (seen, _watching) = watch(&store, move |rel, stage| {
            if rel == TO && stage == Stage::CopyCreate {
                std::fs::remove_dir(&gone)?;
                flag.store(true, Ordering::SeqCst);
            }
            Ok(())
        });
        let copied = store.copy_aside(FROM, TO);
        assert!(removed.load(Ordering::SeqCst), "the directory went");
        assert!(matches!(copied, CopyAside::NotDone(_)), "{copied:?}");
        assert!(seen.take().contains(&at(TO, Stage::CopyCreate)));
        assert_eq!(std::fs::read(records.join(FROM)).unwrap(), b"record");
        assert!(!records.join(TO).exists());
    }

    /// Copies of three records aside to one name take that name, then
    /// `~2`, then `~3`.
    #[test]
    fn copies_to_one_name_take_it_then_the_numbered_names_in_order() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        let sources = [
            "v1/documents/a.md.json",
            "v1/documents/b.md.json",
            "v1/documents/c.md.json",
        ];
        let mut names = Vec::new();
        for from in sources {
            write(&store, from, from.as_bytes());
            names.push(copy_name(store.copy_aside(from, TO)));
        }
        assert_eq!(names, vec![TO.to_string(), numbered(2), numbered(3)]);
        for (name, from) in names.iter().zip(sources) {
            assert_eq!(std::fs::read(records.join(name)).unwrap(), from.as_bytes());
        }
    }

    /// A record larger than the copy's stream buffer, and than the store's
    /// transfer bound, is copied whole, in as many writes as it has chunks.
    #[test]
    fn a_record_larger_than_the_stream_buffer_copies_whole() {
        let (dir, store) = store();
        let records = dir.path().join("records");
        let bytes: Vec<u8> = (0..3 * 1024 * 1024 + 17u32)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        std::fs::create_dir_all(records.join("v1/documents")).unwrap();
        std::fs::write(records.join(FROM), &bytes).unwrap();
        let (seen, _watching) = watch(&store, nothing);
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        let writes = seen
            .take()
            .iter()
            .filter(|(_, stage)| *stage == Stage::CopyWrite)
            .count();
        assert!(writes > 1, "{writes}");
        assert_eq!(writes, bytes.len().div_ceil(COPY_CHUNK));
        assert!(std::fs::read(records.join(TO)).unwrap() == bytes);
    }

    const RECORD: &str = "v1/documents/a.md.json";

    fn publish(store: &SidecarStore, rel: &str, bytes: &'static [u8]) -> Outcome<FileStat> {
        store.publish_record(rel, AtomicWriteKind::Bytes, |sink| sink.write_chunk(bytes))
    }

    const TAIL: &str = "lineage/f/n.md/tail";

    #[test]
    fn cache_replacement_renames_a_temporary_beside_the_old_file_without_syncing() {
        let (dir, store) = store();
        done(publish(&store, "lineage/f/n.md/record", b"record"));
        done(store.replace_cache(TAIL, b"old"));
        let folder = store.root().join("lineage/f/n.md");
        let alias = dir.path().join("alias");
        std::fs::hard_link(folder.join("tail"), &alias).unwrap();

        #[cfg(unix)]
        let (operations, _observing) = {
            use crate::fs_ops::durability_hooks;
            let thread = std::thread::current().id();
            let ops = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&ops);
            let guard = durability_hooks::observe(move |op| {
                if std::thread::current().id() == thread {
                    log.lock().unwrap().push(op.clone());
                }
                Ok(())
            });
            (ops, guard)
        };
        let held = folder.clone();
        let (seen, _watching) = watch(&store, move |_, stage| {
            if stage == Stage::CacheRename {
                assert_eq!(std::fs::read(held.join("tail"))?, b"old");
                let temps: Vec<_> = std::fs::read_dir(&held)?
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .filter(|name| fs_ops::is_made_temp_name(name))
                    .collect();
                assert_eq!(temps.len(), 1);
                assert_eq!(std::fs::read(held.join(&temps[0]))?, b"new");
            }
            Ok(())
        });
        done(store.replace_cache(TAIL, b"new"));
        assert_eq!(
            seen.take(),
            [
                at(TAIL, Stage::CacheStart),
                at(TAIL, Stage::CacheRename),
                at(TAIL, Stage::CacheEnd),
            ]
        );
        #[cfg(unix)]
        assert_eq!(
            *operations.lock().unwrap(),
            [fs_ops::durability_hooks::Op::Publish {
                dir: fs_ops::durability_hooks::node(&folder).unwrap(),
                leaf: "tail".into(),
            }]
        );
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        assert_eq!(std::fs::read(alias).unwrap(), b"old");
        assert_eq!(std::fs::read(folder.join("tail")).unwrap(), b"new");
    }

    #[test]
    fn cache_failure_keeps_the_old_file_before_rename_and_is_unknown_afterwards() {
        let (_dir, store) = store();
        write(&store, TAIL, b"old");
        for stage in [Stage::CacheStart, Stage::CacheRename, Stage::CacheEnd] {
            let (seen, _watching) = watch(&store, fail_at(TAIL, stage));
            let result = store.replace_cache(TAIL, b"new");
            assert!(seen.take().contains(&at(TAIL, stage)));
            let expected = if stage == Stage::CacheEnd {
                assert!(matches!(result, Outcome::Unknown(_)), "{result:?}");
                b"new"
            } else {
                assert!(matches!(result, Outcome::NotDone(_)), "{result:?}");
                b"old"
            };
            assert_eq!(std::fs::read(store.root().join(TAIL)).unwrap(), expected);
            assert_eq!(
                std::fs::read_dir(store.root().join("lineage/f/n.md"))
                    .unwrap()
                    .count(),
                1
            );
        }
    }

    /// Encoding a valid document inserts a component per parent. The
    /// resulting path exceeds a single Unix pathname and Windows MAX_PATH.
    #[test]
    fn deep_lineage_records_and_caches_survive_reopen_and_inventory() {
        let (dir, store) = store();
        let parent = format!("{}\u{96ea}", "x".repeat(187));
        let name = format!("{}.md", "y".repeat(238));
        assert!(format!("{parent}/").repeat(20).len() + name.len() < 4096);
        let folder = format!("lineage/{}f/{name}", format!("d/{parent}/").repeat(20));
        let record = format!("{folder}/record");
        let tail = format!("{folder}/tail");
        assert!(folder.len() > 4096);
        assert!(store.list("lineage").unwrap().records.is_empty());
        assert_eq!(store.read_strict(&record, 8).unwrap(), StrictRead::Absent);
        assert!(matches!(
            store.replace_cache(&tail, b"new"),
            Outcome::NotDone(_)
        ));
        assert!(!store.root().join("lineage").exists());

        done(publish(&store, &record, b"first"));
        done(store.replace_cache(&tail, b"old"));
        done(publish(&store, &record, b"second"));
        done(store.replace_cache(&tail, b"new"));
        let oversized = vec![0; (1 << 20) + 1];
        let refused = store.publish_record(&record, AtomicWriteKind::Bytes, |sink| {
            sink.write_chunk(&oversized)
        });
        assert!(matches!(
            refused,
            Outcome::NotDone(ChanError::WriteTooLarge { .. })
        ));
        assert!(matches!(
            store.replace_cache(&tail, &oversized),
            Outcome::NotDone(ChanError::WriteTooLarge { .. })
        ));
        let too_long = format!("{folder}/d/{}/record", "x".repeat(256));
        assert!(matches!(
            publish(&store, &too_long, b"x"),
            Outcome::NotDone(_)
        ));
        assert!(matches!(
            store.replace_cache(&too_long, b"x"),
            Outcome::NotDone(_)
        ));
        drop(store);

        let root = dir.path().join("records");
        let read = SidecarStore::open_existing(root.clone()).unwrap().unwrap();
        for at in ["lineage", &folder] {
            let listed = read.list(at).unwrap();
            assert!(listed.unreadable.is_empty(), "{:?}", listed.unreadable);
            assert_eq!(sorted(listed.records), [record.clone(), tail.clone()]);
        }
        assert_eq!(
            read.read_strict(&record, 6).unwrap(),
            StrictRead::Bytes(b"second".to_vec())
        );
        assert_eq!(
            read.read_strict(&tail, 3).unwrap(),
            StrictRead::Bytes(b"new".to_vec())
        );
        drop(read);
        let store = SidecarStore::open(root, dir.path(), 1 << 20).unwrap();
        done(store.remove_reported(&tail));
        done(store.remove_reported(&record));
        assert!(store.list("lineage").unwrap().records.is_empty());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_link_inside_the_store_is_never_a_path_to_another_history() {
        let (_dir, store) = store();
        let record = "lineage/d/real/f/a.md/record";
        done(publish(&store, record, b"old"));
        let parent = store.root().join("lineage/d");
        #[cfg(unix)]
        std::os::unix::fs::symlink("real", parent.join("alias")).unwrap();
        #[cfg(windows)]
        {
            // A directory junction needs no symlink privilege.
            let status = std::process::Command::new("cmd.exe")
                .current_dir(&parent)
                .args(["/D", "/C", "mklink", "/J", "alias", "real"])
                .status()
                .unwrap();
            assert!(status.success(), "creating the junction failed: {status}");
        }
        assert!(store.list("lineage/d/alias/f").is_err());
        let alias = "lineage/d/alias/f/a.md/record";
        assert!(store.read_strict(alias, 8).is_err());
        assert!(matches!(
            publish(&store, alias, b"new"),
            Outcome::NotDone(_)
        ));
        for path in [
            alias,
            "lineage/d/alias/f/a.md/tail",
            "../escape",
            "lineage/d/real/f/a.md",
        ] {
            assert!(
                matches!(store.replace_cache(path, b"new"), Outcome::NotDone(_)),
                "{path}"
            );
        }
        let listed = store.list("lineage").unwrap();
        assert_eq!(listed.records, [record]);
        assert_eq!(
            store.read_strict(record, 8).unwrap(),
            StrictRead::Bytes(b"old".to_vec())
        );
    }

    /// The first publication of a record three new directories down makes
    /// and anchors every directory up to the store's root while the record's
    /// directory holds nothing, so before its temporary exists; a second one
    /// anchors nothing again and syncs the record's directory alone.
    #[test]
    fn a_first_record_publication_anchors_every_directory_before_its_temporary_exists() {
        const DEEP: &str = "v1/documents/a/b/c.md.json";
        let (_dir, store) = store();
        let folder = store.root().join("v1/documents/a/b");
        let held = Arc::new(Mutex::new(Vec::new()));
        let (looked, entries) = (folder.clone(), Arc::clone(&held));
        let (seen, _watching) = watch(&store, move |_, stage| {
            if matches!(stage, Stage::WalkSync | Stage::PublishStart) {
                let names = std::fs::read_dir(&looked).map_or(0, |names| names.count());
                entries.lock().unwrap().push(names);
            }
            Ok(())
        });
        done(publish(&store, DEEP, b"first"));
        assert_eq!(
            seen.take(),
            vec![
                at("v1", Stage::WalkMkdir),
                at("", Stage::WalkSync),
                at("v1/documents", Stage::WalkMkdir),
                at("v1", Stage::WalkSync),
                at("v1/documents/a", Stage::WalkMkdir),
                at("v1/documents", Stage::WalkSync),
                at("v1/documents/a/b", Stage::WalkMkdir),
                at("v1/documents/a", Stage::WalkSync),
                at(DEEP, Stage::PublishStart),
                at(DEEP, Stage::PublishEnd),
            ]
        );
        assert_eq!(*held.lock().unwrap(), vec![0; 5]);
        assert_eq!(std::fs::read(folder.join("c.md.json")).unwrap(), b"first");

        #[cfg(unix)]
        let (synced, _observing) = {
            use crate::fs_ops::durability_hooks::{self, Op};
            let dirs: Vec<(durability_hooks::Node, &str)> = [
                "",
                "v1",
                "v1/documents",
                "v1/documents/a",
                "v1/documents/a/b",
            ]
            .into_iter()
            .map(|rel| {
                (
                    durability_hooks::node(&store.root().join(rel)).unwrap(),
                    rel,
                )
            })
            .collect();
            let synced = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&synced);
            let observing = durability_hooks::observe(move |op| {
                if let Op::SyncDir(node) = op {
                    if let Some((_, rel)) = dirs.iter().find(|(dir, _)| dir == node) {
                        log.lock().unwrap().push(rel.to_string());
                    }
                }
                Ok(())
            });
            (synced, observing)
        };
        done(publish(&store, DEEP, b"second"));
        assert_eq!(
            seen.take(),
            vec![at(DEEP, Stage::PublishStart), at(DEEP, Stage::PublishEnd)]
        );
        #[cfg(unix)]
        assert_eq!(
            *synced.lock().unwrap(),
            vec!["v1/documents/a/b".to_string()]
        );
        assert_eq!(std::fs::read(folder.join("c.md.json")).unwrap(), b"second");
    }

    /// A publication that fails before its rename is issued is not done and
    /// leaves the old record at its name: at the walk's sync, at its start,
    /// and in its `feed`.
    #[test]
    fn a_record_publication_that_fails_before_its_rename_is_not_done_and_keeps_the_old_record() {
        let (_dir, store) = store();
        let name = store.root().join(RECORD);
        write(&store, RECORD, b"old");
        for (rel, stage) in [("", Stage::WalkSync), (RECORD, Stage::PublishStart)] {
            let (seen, _watching) = watch(&store, fail_at(rel, stage));
            let published = publish(&store, RECORD, b"new");
            assert!(
                matches!(published, Outcome::NotDone(_)),
                "{stage:?}: {published:?}"
            );
            assert!(seen.take().contains(&at(rel, stage)), "{stage:?}");
            assert_eq!(std::fs::read(&name).unwrap(), b"old", "{stage:?}");
        }
        let fed = std::sync::atomic::AtomicBool::new(false);
        let published = store.publish_record(RECORD, AtomicWriteKind::Bytes, |sink| {
            fed.store(true, std::sync::atomic::Ordering::SeqCst);
            sink.write_chunk(b"part")?;
            Err(ChanError::Io("the feed failed".to_string()))
        });
        assert!(fed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(published, Outcome::NotDone(_)), "{published:?}");
        assert_eq!(std::fs::read(&name).unwrap(), b"old");
    }

    /// A publication whose rename was issued and a later stage failed is
    /// unknown, the new bytes at the name: at the sync of the record's
    /// directory, and at its end.
    #[test]
    fn a_record_publication_that_fails_after_its_rename_is_unknown() {
        let (_dir, store) = store();
        let name = store.root().join(RECORD);
        write(&store, RECORD, b"old");
        #[cfg(unix)]
        {
            use crate::fs_ops::durability_hooks::{self, Op};
            use std::sync::atomic::{AtomicBool, Ordering};
            let folder = durability_hooks::node(name.parent().unwrap()).unwrap();
            let fired = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&fired);
            let observing = durability_hooks::observe(move |op| match op {
                Op::SyncDir(node) if *node == folder => {
                    flag.store(true, Ordering::SeqCst);
                    Err(io::Error::other("injected failure"))
                }
                _ => Ok(()),
            });
            let published = publish(&store, RECORD, b"new");
            drop(observing);
            assert!(fired.load(Ordering::SeqCst));
            assert!(matches!(published, Outcome::Unknown(_)), "{published:?}");
            assert_eq!(std::fs::read(&name).unwrap(), b"new");
        }
        let (seen, _watching) = watch(&store, fail_at(RECORD, Stage::PublishEnd));
        let published = publish(&store, RECORD, b"newer");
        assert!(matches!(published, Outcome::Unknown(_)), "{published:?}");
        assert!(seen.take().contains(&at(RECORD, Stage::PublishEnd)));
        assert_eq!(std::fs::read(&name).unwrap(), b"newer");
    }

    /// Move the directory at `name` to `aside` and make a new, empty one at
    /// its name, as another program could between two steps of the store.
    #[cfg(unix)]
    fn move_and_make_again(name: &Path, aside: &Path) -> io::Result<()> {
        std::fs::rename(name, aside)?;
        std::fs::create_dir(name)
    }

    /// An act that moves the directory at `name` to `aside` and makes it
    /// again the first time `stage` is reached named `rel`.
    #[cfg(unix)]
    fn move_once_at(
        rel: &'static str,
        stage: Stage,
        name: PathBuf,
        aside: PathBuf,
    ) -> impl Fn(&str, Stage) -> io::Result<()> + Send + Sync + 'static {
        let once = std::sync::atomic::AtomicBool::new(true);
        move |at, reached| {
            if at == rel
                && reached == stage
                && once.swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                move_and_make_again(&name, &aside)?;
            }
            Ok(())
        }
    }

    /// A publication whose record's directory is moved away and made again
    /// after its walk anchored it is not done: moved at its start, nothing
    /// is published, in the moved directory or the new one; moved after
    /// its rename, the record is not at its name and the answer is unknown.
    /// Either way the next publication walks again, syncs the new
    /// directory's entry in its parent, and is done there.
    #[cfg(unix)]
    #[test]
    fn a_publication_whose_directory_moved_after_its_walk_is_not_done_and_the_next_one_syncs_it() {
        for stage in [Stage::PublishStart, Stage::PublishEnd] {
            let (_dir, store) = store();
            let documents = store.root().join("v1/documents");
            let moved = store.root().join("v1/moved");
            let act = move_once_at(RECORD, stage, documents.clone(), moved.clone());
            let (seen, _watching) = watch(&store, act);
            let published = publish(&store, RECORD, b"first");
            assert!(moved.is_dir(), "{stage:?}: the directory moved");
            match stage {
                Stage::PublishStart => {
                    assert!(
                        matches!(published, Outcome::NotDone(_)),
                        "{stage:?}: the publication is not done: {published:?}"
                    );
                    assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 0, "{stage:?}");
                }
                _ => assert!(
                    matches!(published, Outcome::Unknown(_)),
                    "{stage:?}: the publication is unknown: {published:?}"
                ),
            }
            assert_eq!(
                std::fs::read_dir(&documents).unwrap().count(),
                0,
                "{stage:?}"
            );
            seen.take();
            done(publish(&store, RECORD, b"second"));
            assert!(
                seen.take().contains(&at("v1", Stage::WalkSync)),
                "{stage:?}: the next walk syncs the new directory's entry"
            );
            assert_eq!(
                std::fs::read(documents.join("a.md.json")).unwrap(),
                b"second"
            );
        }
    }

    /// A directory the store anchored that another program moved away and
    /// made again at its name between two publications is not the one the
    /// store anchored: the next walk syncs its entry in its parent.
    #[cfg(unix)]
    #[test]
    fn a_directory_moved_and_made_again_between_publications_is_synced_by_the_next_walk() {
        let (_dir, store) = store();
        done(publish(&store, RECORD, b"first"));
        let documents = store.root().join("v1/documents");
        move_and_make_again(&documents, &store.root().join("v1/moved")).unwrap();
        let (seen, _watching) = watch(&store, nothing);
        done(publish(&store, RECORD, b"second"));
        assert!(
            seen.take().contains(&at("v1", Stage::WalkSync)),
            "the walk syncs the directory made again"
        );
        assert_eq!(
            std::fs::read(documents.join("a.md.json")).unwrap(),
            b"second"
        );
    }

    /// A creation, and a copy, whose directory is moved away and made
    /// again after its walk anchored it, its file synced in the moved one,
    /// is unknown: the file is not at its name. The source of the copy
    /// stays. The next one walks again, syncs the new directory's entry in
    /// its parent, and is done.
    #[cfg(unix)]
    #[test]
    fn a_creation_or_a_copy_whose_directory_moved_after_its_walk_is_unknown() {
        {
            let (_dir, store) = store();
            let journal = "v1/documents/a.md.journal";
            let documents = store.root().join("v1/documents");
            let act = move_once_at(
                "v1/documents",
                Stage::DirSync,
                documents.clone(),
                store.root().join("v1/moved"),
            );
            let (seen, _watching) = watch(&store, act);
            let created = store.create_exclusive(journal, b"first");
            assert!(
                matches!(created, Outcome::Unknown(_)),
                "the creation is unknown: {created:?}"
            );
            assert!(!documents.join("a.md.journal").exists());
            seen.take();
            let _handle = done(store.create_exclusive(journal, b"again"));
            assert!(
                seen.take().contains(&at("v1", Stage::WalkSync)),
                "the next creation's walk syncs the new directory's entry"
            );
        }
        {
            let (_dir, store) = store();
            let unusable = store.root().join("unusable/documents");
            write(&store, FROM, b"record");
            let act = move_once_at(
                TO,
                Stage::CopyReadBack,
                unusable.clone(),
                store.root().join("unusable/moved"),
            );
            let (seen, _watching) = watch(&store, act);
            let copied = store.copy_aside(FROM, TO);
            assert!(
                matches!(copied, CopyAside::Unknown(_)),
                "the copy is unknown: {copied:?}"
            );
            assert!(!unusable.join("a.md.json").exists());
            assert_eq!(std::fs::read(store.root().join(FROM)).unwrap(), b"record");
            seen.take();
            assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
            assert!(
                seen.take().contains(&at("unusable", Stage::WalkSync)),
                "the next copy's walk syncs the new directory's entry"
            );
            assert_eq!(
                std::fs::read(unusable.join("a.md.json")).unwrap(),
                b"record"
            );
        }
    }

    /// A removal whose record's directory is moved away and made again,
    /// with another file at the record's name, between its walk and its
    /// unlink is unknown: it unlinked in the directory its walk reached,
    /// which is no longer at its path, and the file in the new one is still
    /// there. The next removal walks again and is done.
    #[cfg(unix)]
    #[test]
    fn a_removal_whose_directory_moved_after_its_walk_is_unknown_and_the_next_one_is_done() {
        let (_dir, store) = store();
        write(&store, RECORD, b"first");
        let documents = store.root().join("v1/documents");
        let moved = store.root().join("v1/moved");
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let act = {
            let (documents, moved, fired) = (documents.clone(), moved.clone(), Arc::clone(&fired));
            move |at: &str, reached: Stage| {
                if at == RECORD
                    && reached == Stage::Unlink
                    && fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
                {
                    move_and_make_again(&documents, &moved)?;
                    std::fs::write(documents.join("a.md.json"), b"theirs")?;
                }
                Ok(())
            }
        };
        let (_seen, _watching) = watch(&store, act);
        let removed = store.remove_reported(RECORD);
        assert!(
            matches!(removed, Outcome::Unknown(_)),
            "the removal is unknown: {removed:?}"
        );
        assert_eq!(
            std::fs::read(documents.join("a.md.json")).unwrap(),
            b"theirs",
            "the file in the new directory stays"
        );
        assert!(
            !moved.join("a.md.json").exists(),
            "the walked directory's file is removed"
        );
        done(store.remove_reported(RECORD));
        assert!(!documents.join("a.md.json").exists(), "the next removal");
        assert_eq!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both removals reached their unlink"
        );
    }

    const JOURNAL: &str = "v1/documents/a.md.journal";

    /// The bytes of a journal of one frame, whole.
    fn whole_journal() -> Vec<u8> {
        let mut bytes = crate::journal_frames::MAGIC.to_vec();
        bytes.extend(crate::journal_frames::frame(b"{\"batch\":1}").unwrap());
        bytes
    }

    /// The guard's refusal of a wipe of `store`: the files it holds back,
    /// and its text.
    fn refusal(store: &SidecarStore) -> (Vec<String>, String) {
        match refuse_over_unsaved_text(store.root(), None) {
            Err(error @ ChanError::UnsavedRecoveryText { .. }) => {
                let text = error.to_string();
                let ChanError::UnsavedRecoveryText { records, .. } = error else {
                    unreachable!()
                };
                (records, text)
            }
            other => panic!("the guard answered {other:?}"),
        }
    }

    fn times(text: &str, name: &str) -> usize {
        text.matches(name).count()
    }

    /// A record and its journal hold a wipe back as one document, named once
    /// by its record, both files listed.
    #[test]
    fn the_guard_names_a_record_and_its_journal_once() {
        let (_dir, store) = store();
        write(&store, RECORD, b"{}");
        write(&store, JOURNAL, &whole_journal());
        let (records, text) = refusal(&store);
        assert_eq!(records, vec![JOURNAL.to_string(), RECORD.to_string()]);
        assert_eq!(times(&text, "v1/documents/a.md"), 1, "{text}");
        assert!(text.contains(RECORD), "{text}");
    }

    /// A journal with no record beside it whose frames are whole, or end
    /// torn, holds nothing back: nothing will read it.
    #[test]
    fn the_guard_holds_nothing_back_for_a_void_journal_alone() {
        use crate::journal_frames::{walk, End};
        let whole = whole_journal();
        let torn = whole[..whole.len() - 3].to_vec();
        for (bytes, end) in [(whole, End::Whole), (torn, End::Torn)] {
            assert_eq!(walk(&bytes).end, end);
            let (_dir, store) = store();
            write(&store, JOURNAL, &bytes);
            let guarded = refuse_over_unsaved_text(store.root(), None);
            assert!(guarded.is_ok(), "{end:?}: {guarded:?}");
            assert!(store.root().join(JOURNAL).is_file());
        }
    }

    /// A record and its journal set aside hold a wipe back as one document:
    /// named once, both files listed.
    #[test]
    fn the_guard_names_a_set_aside_record_and_journal_once_and_lists_both() {
        let (_dir, store) = store();
        let (record, journal) = (
            "unusable/documents/a.md.json",
            "unusable/documents/a.md.journal",
        );
        write(&store, record, b"not json");
        write(&store, journal, &whole_journal());
        let (records, text) = refusal(&store);
        assert_eq!(records, vec![journal.to_string(), record.to_string()]);
        assert_eq!(times(&text, "unusable/documents/a.md"), 1, "{text}");
        assert!(text.contains(record), "{text}");
        assert_eq!(
            group_held_files(&records),
            vec![HeldGroup {
                name: record.to_string(),
                files: vec![record.to_string(), journal.to_string()],
            }]
        );
    }

    /// A journal set aside alone is listed whatever it holds, and named once.
    #[test]
    fn the_guard_names_a_journal_set_aside_alone_once() {
        let (_dir, store) = store();
        let journal = "unusable/documents/a.md.journal";
        write(&store, journal, &whole_journal());
        let (records, text) = refusal(&store);
        assert_eq!(records, vec![journal.to_string()]);
        assert_eq!(times(&text, "unusable/documents/a.md"), 1, "{text}");
        assert!(text.contains(journal), "{text}");
    }

    /// A journal with no record beside it whose framing is damaged may be an
    /// artifact a person wants: it holds a wipe back, named once.
    #[test]
    fn the_guard_holds_back_a_damaged_journal_alone_and_names_it_once() {
        let (_dir, store) = store();
        write(&store, JOURNAL, b"these bytes are not a journal");
        assert_eq!(
            crate::journal_frames::walk(b"these bytes are not a journal").end,
            crate::journal_frames::End::Damaged
        );
        let (records, text) = refusal(&store);
        assert_eq!(records, vec![JOURNAL.to_string()]);
        assert_eq!(times(&text, "v1/documents/a.md"), 1, "{text}");
        assert!(text.contains(JOURNAL), "{text}");
    }

    /// Only a regular file is a journal, as only one is a record: a
    /// directory, a FIFO or a symbolic link at the name of a journal with no
    /// record beside it is skipped, holds nothing back and is left where it
    /// is, and the link is not followed to the damaged bytes it names.
    #[cfg(unix)]
    #[test]
    fn the_guard_skips_a_directory_a_fifo_or_a_link_at_a_journals_name() {
        let (dir, store) = store();
        let (folder, fifo, link) = (
            "v1/documents/d.md.journal",
            "v1/documents/f.md.journal",
            "v1/documents/l.md.journal",
        );
        std::fs::create_dir_all(store.root().join(folder)).unwrap();
        mkfifo(&store.root().join(fifo));
        let damaged = dir.path().join("damaged");
        std::fs::write(&damaged, b"these bytes are not a journal").unwrap();
        std::os::unix::fs::symlink(&damaged, store.root().join(link)).unwrap();
        let root = store.root().to_path_buf();
        let guarded =
            bounded(move || refuse_over_unsaved_text(&root, None).map_err(|e| e.to_string()));
        assert_eq!(guarded, Ok(()));
        assert_eq!(kind(&store.root().join(folder)), "directory");
        assert_eq!(kind(&store.root().join(fifo)), "fifo");
        assert_eq!(kind(&store.root().join(link)), "symlink");
    }

    /// A workspace folder whose name ends in `.journal` leaves a directory
    /// of that name in the store once its records are gone: it is no
    /// journal, and a wipe goes ahead over it, empty or holding only a void
    /// journal.
    #[test]
    fn a_directory_left_at_a_journals_name_holds_nothing_back() {
        let (_dir, store) = store();
        let folder = store.root().join("v1/documents/x.journal");
        std::fs::create_dir_all(&folder).unwrap();
        let guarded = refuse_over_unsaved_text(store.root(), None);
        assert!(guarded.is_ok(), "empty: {guarded:?}");
        write(
            &store,
            "v1/documents/x.journal/a.md.journal",
            &whole_journal(),
        );
        let guarded = refuse_over_unsaved_text(store.root(), None);
        assert!(guarded.is_ok(), "with a void journal: {guarded:?}");
        assert!(folder.is_dir());
    }

    /// A journal that is a regular file when it is listed and something else
    /// when it is read is no journal: it holds nothing back.
    #[cfg(unix)]
    #[test]
    fn a_journal_that_is_no_regular_file_when_it_is_read_holds_nothing_back() {
        let (_dir, store) = store();
        write(&store, JOURNAL, b"these bytes are not a journal");
        let name = store.root().join(JOURNAL);
        let (seen, _watching) = watch(&store, move |rel, stage| {
            if rel == JOURNAL && stage == Stage::ReadOpen {
                std::fs::remove_file(&name)?;
                std::fs::create_dir(&name)?;
            }
            Ok(())
        });
        let guarded = refuse_over_unsaved_text(store.root(), None);
        assert!(seen.take().contains(&at(JOURNAL, Stage::ReadOpen)));
        assert!(guarded.is_ok(), "{guarded:?}");
        assert!(store.root().join(JOURNAL).is_dir());
    }

    /// A journal with no record beside it that cannot be read holds a wipe
    /// back, named once, whatever it would hold.
    #[cfg(unix)]
    #[test]
    fn the_guard_holds_back_a_journal_alone_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, store) = store();
        write(&store, JOURNAL, &whole_journal());
        let path = store.root().join(JOURNAL);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&path).is_ok() {
            eprintln!("SKIPPED: this process reads a file of mode 0o000");
            return;
        }
        let (records, text) = refusal(&store);
        assert_eq!(records, vec![JOURNAL.to_string()]);
        assert_eq!(times(&text, "v1/documents/a.md"), 1, "{text}");
    }

    /// A document's records and journals, live or set aside with their
    /// numbers, group by the path they spell in one directory, records first
    /// and the unnumbered first; a drawing's records, and any other file,
    /// stand alone.
    #[test]
    fn grouping_joins_a_documents_files_and_leaves_every_other_file_alone() {
        let files: Vec<String> = [
            "unusable/documents/a.md.journal~2",
            "unusable/documents/a.md.json~2",
            "unusable/documents/a.md.journal",
            "unusable/documents/a.md.json",
            "unusable/scenes/x.excalidraw.json",
            "unusable/scenes/x.excalidraw.json~2",
            "v1/documents/a.md.json",
            "v1/documents/sub/b.md.journal",
            "v1/other.json",
        ]
        .map(String::from)
        .to_vec();
        let groups: Vec<(String, Vec<String>)> = group_held_files(&files)
            .into_iter()
            .map(|group| (group.name, group.files))
            .collect();
        let group = |name: &str, files: &[&str]| {
            (
                name.to_string(),
                files.iter().map(|file| file.to_string()).collect(),
            )
        };
        assert_eq!(
            groups,
            vec![
                group(
                    "unusable/documents/a.md.json",
                    &[
                        "unusable/documents/a.md.json",
                        "unusable/documents/a.md.json~2",
                        "unusable/documents/a.md.journal",
                        "unusable/documents/a.md.journal~2",
                    ]
                ),
                group(
                    "unusable/scenes/x.excalidraw.json",
                    &["unusable/scenes/x.excalidraw.json"]
                ),
                group(
                    "unusable/scenes/x.excalidraw.json~2",
                    &["unusable/scenes/x.excalidraw.json~2"]
                ),
                group("v1/documents/a.md.json", &["v1/documents/a.md.json"]),
                group(
                    "v1/documents/sub/b.md.journal",
                    &["v1/documents/sub/b.md.journal"]
                ),
                group("v1/other.json", &["v1/other.json"]),
            ]
        );
    }

    /// Log, until the guard drops, each directory sync met at the
    /// durability seam that syncs one of `dirs`, by its name, in order, and
    /// fail the sync of the one named `failing`. Each path is looked at when
    /// a sync is met, so a directory the watched operation makes is seen.
    #[cfg(unix)]
    fn synced(
        dirs: Vec<(&'static str, PathBuf)>,
        failing: Option<&'static str>,
    ) -> (
        Arc<Mutex<Vec<&'static str>>>,
        crate::fs_ops::durability_hooks::ObserverGuard,
    ) {
        use crate::fs_ops::durability_hooks::{self, Op};
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        let observing = durability_hooks::observe(move |op| {
            let Op::SyncDir(node) = op else {
                return Ok(());
            };
            for (name, path) in &dirs {
                if durability_hooks::node(path).is_ok_and(|at| at == *node) {
                    seen.lock().unwrap().push(*name);
                    if failing == Some(*name) {
                        return Err(io::Error::other("injected failure"));
                    }
                }
            }
            Ok(())
        });
        (log, observing)
    }

    /// The directories of a store at `<home>/workspaces/key/editor-sessions`
    /// above its root, by name, up to and with `home`, and the one above
    /// `home`.
    #[cfg(unix)]
    fn above_root(home: &Path) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("root", home.join("workspaces/key/editor-sessions")),
            ("key", home.join("workspaces/key")),
            ("workspaces", home.join("workspaces")),
            ("home", home.to_path_buf()),
            ("above", home.parent().unwrap().to_path_buf()),
        ]
    }

    /// Every open of a store syncs each directory above its root, nearest
    /// first, up to and with its top: the first open, which makes the root,
    /// and one over a root an earlier open made, which remembers nothing of
    /// it. Neither the root nor anything above the top is synced.
    #[cfg(unix)]
    #[test]
    fn every_open_syncs_each_directory_above_the_root_up_to_the_top() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let root = home.join("workspaces/key/editor-sessions");
        let (log, _observing) = synced(above_root(&home), None);
        let first = SidecarStore::open(root.clone(), &home, 1 << 20).unwrap();
        assert!(root.is_dir());
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec!["key", "workspaces", "home"]
        );
        drop(first);
        let _again = SidecarStore::open(root, &home, 1 << 20).unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["key", "workspaces", "home"]);
    }

    /// A store whose root's path goes through a link into another tree
    /// opens: the climb from the root's own handle syncs the directories the
    /// root really lies in, nearest first, never meets the top it was named
    /// under, and does not sync it.
    #[cfg(unix)]
    #[test]
    fn a_store_reached_through_a_link_syncs_the_parents_it_really_has() {
        let dir = tempfile::tempdir().unwrap();
        let (home, elsewhere) = (dir.path().join("home"), dir.path().join("elsewhere"));
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir_all(elsewhere.join("ws")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("ws"), home.join("workspaces")).unwrap();
        let (log, _observing) = synced(
            vec![
                ("key", elsewhere.join("ws/key")),
                ("ws", elsewhere.join("ws")),
                ("elsewhere", elsewhere.clone()),
                ("tmp", dir.path().to_path_buf()),
                ("home", home.clone()),
            ],
            None,
        );
        let store = SidecarStore::open(home.join("workspaces/key/editor-sessions"), &home, 1 << 20)
            .unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["key", "ws", "elsewhere", "tmp"]);
        write(&store, "v1/a.json", b"{}");
        assert!(elsewhere.join("ws/key/editor-sessions/v1/a.json").is_file());
    }

    /// A top that cannot be looked at is never met: the open climbs past
    /// where it would be and syncs every directory it reaches.
    #[cfg(unix)]
    #[test]
    fn an_open_whose_top_cannot_be_looked_at_syncs_every_parent_it_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let (log, _observing) = synced(above_root(&home), None);
        SidecarStore::open(
            home.join("workspaces/key/editor-sessions"),
            &dir.path().join("absent"),
            1 << 20,
        )
        .unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            vec!["key", "workspaces", "home", "above"]
        );
    }

    /// A sync above the root that fails fails the open: nothing may be
    /// claimed anchored under a root that is not.
    #[cfg(unix)]
    #[test]
    fn an_open_whose_sync_above_the_root_fails_fails() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = home.join("workspaces/key/editor-sessions");
        std::fs::create_dir_all(&root).unwrap();
        let (log, _observing) = synced(above_root(&home), Some("workspaces"));
        match SidecarStore::open(root, &home, 1 << 20) {
            Ok(_) => panic!("the open went on over a sync that failed"),
            Err(error) => assert!(error.to_string().contains("injected failure"), "{error}"),
        }
        assert_eq!(*log.lock().unwrap(), vec!["key", "workspaces"]);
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

    /// An open record of one file's move on ext4, its one source a dirty document.
    const OPEN_FILE: &str = r#"{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"}"#;

    /// A held envelope over that record: one private name owed, no path.
    const HELD_DEBT: &str = r#"{"format":1,"open":{"format":1,"intent_id":"000102030405060708090a0b0c0d0e0f","order":"13","src":"notes/a.md","dst":"archive/a.md","kind":"file","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131073","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"131080"},"dst":{"dev":"2049","id":"131090"}},"case_only":false,"private_leaf":".chan-write-new-1f-0000000000000007","probe_leaf":".chan-write-new-1f-0000000000000008","placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":null}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"dirty","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"}],"files":[],"installed":false,"state":"Open","created_at":"1798400000000","completed_at":null,"sha256":"44c85bc0673f014c5b897c3da6bd9d0202c67305ce16996fa5f98aa0911bb4c3"},"private_pending":[{"path":"notes/.chan-write-new-1f-0000000000000007","role":"private_leaf","witness":null}],"paths":[],"sha256":"2b05992e80d41bba40016be539281c86561ad58de049b6656868191734d1d727"}"#;

    /// A done record: two documents landed, one at a version and one at none, and a drawing.
    const DONE: &str = r#"{"format":1,"intent_id":"505152535455565758595a5b5c5d5e5f","order":"12","src":"notes","dst":"archive","kind":"dir","src_identity":{"fs":"ext4","root_dev":"2049","root_ino":"2","dev":"2049","ino":"131072","volume":{"fsid":["305419896","2596069104"],"uuid":null},"subvol":null},"parents":{"src":{"dev":"2049","id":"2"},"dst":{"dev":"2049","id":"2"}},"case_only":false,"private_leaf":null,"probe_leaf":null,"placeholder":null,"case_spare":null,"beside":null,"lineage_tmp":null,"aliases":[],"moved_lineages":[{"path":"notes/a.md","epoch":"00112233445566778899aabbccddeeff","new_path":"archive/a.md","landed":{"id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03","version":"7"}},{"path":"notes/c.md","epoch":"ffeeddccbbaa99887766554433221100","new_path":"archive/c.md","landed":{"id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690","version":null}}],"sources":[{"path":"notes/a.md","new_path":"archive/a.md","kind":"document","state":"clean","dev":"2049","id":"131073","len":"6","sha256":"5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"},{"path":"notes/b.excalidraw","new_path":"archive/b.excalidraw","kind":"drawing","state":"clean","dev":"2049","id":"131074","len":"22","sha256":"1abe42bcf65c47c24f4ec8170e3c0c9a788d94ad348969cfd3a214f3e6efc8f2"},{"path":"notes/c.md","new_path":"archive/c.md","kind":"document","state":"dirty","dev":"2049","id":"131075","len":"12","sha256":"d9a4c6676a62cb3b8ca0b8459ab341837cdba8543316c8574b454ccc24d4c690"}],"files":[],"installed":true,"state":"Done","created_at":"1798400000000","completed_at":"1798400000500","sha256":"9a7e1ee5deb3f43a740609f17f539d88dbd10ecee794a3d8fe5fb975f23c0bb5"}"#;

    /// A store holding `files`, each put at its store-relative name with no
    /// help from the store, as a previous process left it.
    fn seeded(files: &[(&str, &str)]) -> (tempfile::TempDir, SidecarStore) {
        let (dir, store) = store();
        for (rel, bytes) in files {
            let path = store.root().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        (dir, store)
    }

    /// What the guard answers for a wipe of `store`: the records it holds
    /// back and what it could not read, or `None` where the wipe may go on.
    fn held_back(store: &SidecarStore) -> Option<(Vec<String>, Vec<String>)> {
        match refuse_over_unsaved_text(store.root(), None) {
            Ok(()) => None,
            Err(ChanError::UnsavedRecoveryText {
                records,
                unreadable,
                ..
            }) => Some((records, unreadable)),
            Err(other) => panic!("the guard answered {other:?}"),
        }
    }

    /// A move that is not done holds a wipe back, by its record and by its
    /// held envelope, each named; a file there that is no record holds it
    /// back as a part of the store that cannot be read. A done move's record
    /// holds nothing back, and neither does a temporary a writer of records
    /// left.
    #[test]
    fn wipe_refusal_names_open_and_held_move_intents() {
        let open = "moves/000102030405060708090a0b0c0d0e0f.json";
        let held = "moves-held/000102030405060708090a0b0c0d0e0f.json";
        let done = "moves/505152535455565758595a5b5c5d5e5f.json";

        let (_dir, unfinished) = seeded(&[(open, OPEN_FILE), (held, HELD_DEBT), (done, DONE)]);
        assert_eq!(
            held_back(&unfinished),
            Some((vec![held.to_string(), open.to_string()], Vec::new())),
            "an open record, its held envelope and a done record"
        );

        let (_dir, finished) = seeded(&[(done, DONE)]);
        assert_eq!(held_back(&finished), None, "a done record alone");

        let temporary = "moves/.chan-write-new-1f-0000000000000007";
        let (_dir, abandoned) = seeded(&[(temporary, OPEN_FILE)]);
        assert_eq!(held_back(&abandoned), None, "a writer's temporary alone");

        let (_dir, damaged) = seeded(&[(open, "not a record")]);
        assert_eq!(
            held_back(&damaged),
            Some((Vec::new(), vec![open.to_string()])),
            "a file that is no record"
        );
    }

    /// The number of the entry at `path`, looked at without following it.
    fn number_of(path: &Path) -> Option<file_identity::FileNumber> {
        let looked = file_identity::FileNumber::at_path(path);
        looked.ok().flatten().map(|(number, _)| number)
    }

    /// A directory of the store renamed away and back is anchored afresh at
    /// its name: a creation under it syncs each directory on the way again.
    /// One under the name it was renamed to syncs its directories as well,
    /// and one under the name it left makes and syncs new directories. A
    /// copy into it is made afresh, not answered by the copy the store
    /// remembers there.
    #[test]
    fn a_moved_store_tree_is_anchored_afresh_at_both_names() {
        let (_dir, store) = store();
        drop(done(store.create_exclusive("a/sub/x.journal", b"first")));
        done(store.rename_tree_no_replace("a", "b"));
        done(store.rename_tree_no_replace("b", "a"));
        let (seen, watching) = watch(&store, nothing);
        drop(done(store.create_exclusive("a/sub/y.journal", b"back")));
        drop(watching);
        assert_eq!(
            seen.take(),
            vec![
                at("", Stage::WalkSync),
                at("a", Stage::WalkSync),
                at("a/sub/y.journal", Stage::Create),
                at("a/sub/y.journal", Stage::FirstWrite),
                at("a/sub/y.journal", Stage::FileSync),
                at("a/sub", Stage::DirSync),
            ],
            "a creation under a tree renamed away and back syncs each directory on the way"
        );

        done(store.rename_tree_no_replace("a", "b"));
        let (seen, watching) = watch(&store, nothing);
        drop(done(store.create_exclusive("b/sub/z.journal", b"new name")));
        drop(done(store.create_exclusive("a/sub/w.journal", b"old name")));
        drop(watching);
        assert_eq!(
            seen.take(),
            vec![
                at("", Stage::WalkSync),
                at("b", Stage::WalkSync),
                at("b/sub/z.journal", Stage::Create),
                at("b/sub/z.journal", Stage::FirstWrite),
                at("b/sub/z.journal", Stage::FileSync),
                at("b/sub", Stage::DirSync),
                at("a", Stage::WalkMkdir),
                at("", Stage::WalkSync),
                at("a/sub", Stage::WalkMkdir),
                at("a", Stage::WalkSync),
                at("a/sub/w.journal", Stage::Create),
                at("a/sub/w.journal", Stage::FirstWrite),
                at("a/sub/w.journal", Stage::FileSync),
                at("a/sub", Stage::DirSync),
            ],
            "a creation under the new name syncs its directories, one under the old name makes \
             and syncs new ones"
        );

        // A copy the store made into a tree, which is renamed away and back.
        let (_dir, store) = self::store();
        write(&store, FROM, b"record");
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        assert_eq!(copy_name(store.copy_aside(FROM, TO)), TO);
        done(store.rename_tree_no_replace("unusable", "moved"));
        done(store.rename_tree_no_replace("moved", "unusable"));
        let (seen, watching) = watch(&store, nothing);
        let copied = copy_name(store.copy_aside(FROM, TO));
        drop(watching);
        assert_eq!(
            copied,
            numbered(2),
            "a copy into a tree renamed away and back is made afresh"
        );
        assert!(
            seen.take().contains(&at(&numbered(2), Stage::CopyCreate)),
            "the copy is created"
        );

        // Off Unix a directory is not renamed while a handle is open on it
        // or under it: the looks and the barrier keep none.
        #[cfg(windows)]
        {
            let (_dir, store) = self::store();
            drop(done(
                store.create_exclusive("c/sub/x.journal", b"looked at"),
            ));
            assert!(
                matches!(
                    store.spelled("c"),
                    Ok(Spelled::Listed {
                        kind: file_identity::EntryKind3::Directory,
                        ..
                    })
                ),
                "the tree is listed at its name"
            );
            done(store.reprove_placed(Some("c"), &["d"]));
            done(store.reprove_placed(Some("c/sub/x.journal"), &[]));
            done(store.rename_tree_no_replace("c", "d"));
        }
    }

    /// A directory of the store is never renamed onto a name that holds
    /// anything: an empty directory, a directory with a file in it, a file
    /// or a link there refuses the rename with nothing moved and no rename
    /// issued; an empty directory made there after that look is refused by
    /// the rename call itself; on a volume that folds case, another
    /// spelling of the directory's own name refuses it with no rename
    /// issued.
    #[test]
    fn a_store_tree_is_never_moved_onto_a_name_that_exists() {
        // What each arm puts at the destination's name.
        type Occupant = fn(&Path);
        let common: [(&str, Occupant); 3] = [
            ("an empty directory", |at| std::fs::create_dir(at).unwrap()),
            ("a directory with a file in it", |at| {
                std::fs::create_dir(at).unwrap();
                std::fs::write(at.join("theirs"), b"theirs").unwrap();
            }),
            ("a file", |at| std::fs::write(at, b"theirs").unwrap()),
        ];
        #[cfg(unix)]
        let link: [(&str, Occupant); 1] =
            [("a link", |at| std::os::unix::fs::symlink("a", at).unwrap())];
        #[cfg(not(unix))]
        let link: [(&str, Occupant); 0] = [];
        for (what, put) in common.into_iter().chain(link) {
            let (dir, store) = store();
            let records = dir.path().join("records");
            drop(done(store.create_exclusive("a/x.journal", b"moved")));
            put(&records.join("b"));
            let before = (number_of(&records.join("a")), number_of(&records.join("b")));
            let (seen, watching) = watch(&store, nothing);
            let answer = store.rename_tree_no_replace("a", "b");
            drop(watching);
            assert!(
                matches!(&answer, Outcome::NotDone(ChanError::PathAlreadyExists(name)) if name == "b"),
                "a tree is not renamed onto {what}: {answer:?}"
            );
            assert_eq!(
                (number_of(&records.join("a")), number_of(&records.join("b"))),
                before,
                "both names keep what they held ({what})"
            );
            assert!(
                before.0.is_some() && before.1.is_some(),
                "both names held an entry ({what})"
            );
            assert!(
                !seen
                    .take()
                    .iter()
                    .any(|(_, stage)| *stage == Stage::TreeRename),
                "no rename is issued onto {what}"
            );
        }

        // An empty directory made at the destination's name after the look,
        // as the rename is issued: the rename call itself refuses it.
        let (dir, store) = store();
        let records = dir.path().join("records");
        drop(done(store.create_exclusive("a/x.journal", b"moved")));
        let source = number_of(&records.join("a"));
        let made = Arc::new(Mutex::new(None));
        let (target, taken) = (records.join("b"), Arc::clone(&made));
        let (seen, watching) = watch(&store, move |rel, stage| {
            if rel == "a" && stage == Stage::TreeRename {
                std::fs::create_dir(&target)?;
                *taken.lock().unwrap() = number_of(&target);
            }
            Ok(())
        });
        let answer = store.rename_tree_no_replace("a", "b");
        drop(watching);
        assert!(
            matches!(&answer, Outcome::NotDone(ChanError::PathAlreadyExists(name)) if name == "b"),
            "a tree is not renamed onto a directory made after the look: {answer:?}"
        );
        let made = *made.lock().unwrap();
        assert!(
            source.is_some() && made.is_some(),
            "the tree and the directory made had numbers: {source:?} {made:?}"
        );
        assert_eq!(
            (number_of(&records.join("a")), number_of(&records.join("b"))),
            (source, made),
            "the tree keeps its name and the destination's name keeps the directory made"
        );
        assert!(
            seen.take().contains(&at("a", Stage::TreeRename)),
            "the rename is issued"
        );

        let test = "a_store_tree_is_never_moved_onto_a_name_that_exists";
        let Some(base) = crate::workspace::casefold_test_dir(test) else {
            return;
        };
        let dir = tempfile::TempDir::new_in(&base).unwrap();
        let records = dir.path().join("records");
        let store = SidecarStore::open(records.clone(), dir.path(), 1 << 20).unwrap();
        drop(done(store.create_exclusive("a/x.journal", b"moved")));
        let number = number_of(&records.join("a"));
        assert!(number.is_some(), "the tree has a number");
        assert_eq!(
            store.spelled("A").ok(),
            number.map(|number| Spelled::Folded { number }),
            "the other spelling answers for the directory"
        );
        let (seen, watching) = watch(&store, nothing);
        let answer = store.rename_tree_no_replace("a", "A");
        drop(watching);
        assert!(
            matches!(&answer, Outcome::NotDone(ChanError::PathAlreadyExists(name)) if name == "A"),
            "a tree is not renamed onto another spelling of its own name: {answer:?}"
        );
        assert!(
            !seen
                .take()
                .iter()
                .any(|(_, stage)| *stage == Stage::TreeRename),
            "no rename is issued onto another spelling of its own name"
        );
        assert_eq!(
            store.spelled("a").ok(),
            number.map(|number| Spelled::Listed {
                number,
                kind: file_identity::EntryKind3::Directory,
            }),
            "the tree keeps its name and its spelling"
        );
    }
}

// Per-workspace Trash. Soft-delete model: `Workspace::remove` moves the
// entry here instead of unlinking it. Apps can list, restore, purge,
// or empty. Expired entries are GC'd lazily on `Workspace::open` and on
// every `trash_*` call (no background thread; matches the codebase's
// sync-only API rule).
//
// Layout (under `paths.trash`, the `trash/` directory of the workspace's
// metadata root under the chan home):
//
//   trash/
//     <id>/
//       payload | payload/   the moved file or directory
//       meta.json            written LAST so a half-written entry
//                            (e.g. crash mid-copy on a cross-fs
//                            workspace) has no meta and the next sweep
//                            treats it as junk.
//       recover-me.txt       present only on the entry the sweep must
//                            NOT treat as junk: the same-fs move took
//                            the content out of the workspace, the meta
//                            write failed, and putting it back failed
//                            too, so this payload is the only copy.
//                            Empty trash keeps it as well; purging it
//                            by id is the only way to delete it. A
//                            delete in flight writes it beside
//                            delete-intent.json and removes it only once
//                            meta.json has landed, or, across devices,
//                            with the intent, so a release that knows
//                            nothing of the intent keeps the entry too.
//       delete-intent.json   present while a delete is still in flight:
//                            it names the source path, the hidden name
//                            the source takes while it moves, the entry
//                            id and whether the move crosses devices.
//                            The entry belongs to that delete, or to the
//                            replay at the next open when the process
//                            died first, so the sweep, the listing,
//                            empty trash, restore and purge by id all
//                            pass it by.
//       staged.json          a cross-device delete's description of its
//                            copy: each entry it took, each file with its
//                            identity and SHA-256, which the original
//                            left under the hidden name is checked
//                            against before any of it is removed.
//
// `<id>` is `unix_nanos`, with a `-N` suffix on the rare same-nanosecond
// collision, taken by an exclusive `create_dir` that retries with a fresh
// id when another removal took the name first. Opaque to callers.
//
// Hidden name: a folder or file being moved to the trash can take, in its
// own folder, the name `.chan-trash-del-<id>` (`TOMBSTONE_PREFIX` plus the
// entry id) for the moment of the move. The name is in the reserved
// namespace `fs_ops::is_atomic_write_temp_name` answers for, so listings,
// recursive walks, indexing, watch events and copies pass it by.
//
// Replay: `Workspace::open` calls `replay_intents` right after it takes the
// writer lock, before anything else reads the trash, to finish or undo each
// delete whose intent is still in its entry.
//
// A trash root contains ONLY entry dirs. Never nest another store (or
// any non-entry file) inside a swept root: the sweep classifies any
// child without a parsable meta.json as a half-written entry and
// reclaims it wholesale, so a nested bucket is destroyed on the next
// sweep no matter what it holds.
//
// Cross-filesystem note: state_dir and the workspace root may be on
// different mounts (external disk, network workspace). We try
// `fs::rename` first (atomic on the same fs); on failure we fall
// back to copy-then-remove. The fallback writes meta.json BEFORE
// removing the source, so a remove failure leaves a complete trash
// entry plus a partial source (recoverable) instead of data loss.
// The rename lane has no such ordering available -- after the rename
// the payload IS the content -- so it undoes the rename when the meta
// write fails, and marks the entry when even that fails.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{ChanError, Result};
use crate::fs_ops;
use crate::rooted_fs::{linked_free_name, move_to_free_name, FreeName, RootedFs};

/// Retention period for ordinary trash entries: 30 days.
pub const TRASH_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;

/// Prefix of the hidden name a folder or file takes, in its own folder, for
/// the moment it is being moved to the trash: `.chan-trash-del-<id>`, the
/// id of the entry it moves into. The name is part of the reserved
/// namespace (see `fs_ops::is_atomic_write_temp_name`), so nothing that
/// lists, walks, indexes, watches or copies the tree reports it.
pub(crate) const TOMBSTONE_PREFIX: &str = ".chan-trash-del-";

/// File in an entry naming a delete still in flight (see [`DeleteIntent`]).
/// While it is present the entry belongs to that delete, or to the replay
/// at the next open, and every trash operation passes the entry by.
pub(crate) const INTENT_FILE: &str = "delete-intent.json";

/// The one [`DeleteIntent`] layout this build reads and writes.
pub(crate) const INTENT_VERSION: u32 = 1;

/// How many fresh ids [`reserve_entry`] tries before it gives up.
const RESERVE_ATTEMPTS: usize = 128;

/// The name a delete's source takes inside its entry.
pub(crate) const PAYLOAD: &str = "payload";

/// The name a delete's device probe takes inside its entry, for the moment
/// between its rename into the entry and its removal there.
pub(crate) const PROBE: &str = "probe";

/// File in the entry of a cross-device delete describing its copy: every
/// entry it took, each file with its identity and its SHA-256, written once
/// the copy is made and never rewritten. It holds no user content.
pub(crate) const STAGED_FILE: &str = "staged.json";

/// Held by a delete from the `create_dir` of its entry until its intent and
/// marker have landed, and by the sweep, an empty trash, a purge by id and a
/// restore while they read the entry they decide on. Until its intent lands,
/// an entry being reserved looks exactly like a crash leftover (a folder
/// with no `meta.json`), and a look taken without the lock can go stale the
/// moment after: the delete's birth completes and the delete runs on to its
/// `meta.json` while the look still reads as no delete in flight. Under the
/// lock an entry is either not born yet or has its intent, and the reads
/// that decide are taken there, the intent first: a delete unlinks its
/// intent only once its `meta.json` has landed, and takes no lock to do it,
/// so only a `meta.json` read after an intent found absent says what the
/// entry is. Read the other way round, "no `meta.json`, then no intent" can
/// straddle a whole delete and read its finished entry as junk. The removal
/// or restore that follows runs once the lock is
/// released: an entry with no intent once its birth is over never gains one,
/// since every delete takes a fresh entry by an exclusive `create_dir`, so
/// the decision holds without the lock and no reservation waits on a long
/// removal. One lock for every trash folder of the process: births are rare
/// and short.
static ENTRY_BIRTHS: Mutex<()> = Mutex::new(());

/// Take [`ENTRY_BIRTHS`] for an entry of `trash_dir`, waiting while another
/// thread holds it. A poisoned lock guards no data and is taken.
pub(crate) fn hold_entry_births(trash_dir: &Path) -> MutexGuard<'static, ()> {
    match ENTRY_BIRTHS.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => {
            #[cfg(test)]
            birth_waits::waited(trash_dir);
            #[cfg(not(test))]
            let _ = trash_dir;
            ENTRY_BIRTHS.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }
}

/// Tells a test that a thread working on a given trash folder found
/// [`ENTRY_BIRTHS`] held and is about to wait for it, so the test can order
/// a sweep or a reservation against its own hold of the lock without
/// sleeping; lets a test pause the sweep, an empty trash or a listing
/// between its look at an entry without the lock and what it does next, and
/// the read of an entry under the lock between its `meta.json` and what it
/// reads next; and lets a test pause a reservation right after it made its
/// entry's folder.
#[cfg(test)]
pub(crate) mod birth_waits {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    type Listener = Box<dyn Fn() + Send>;
    static LISTENERS: LazyLock<Mutex<HashMap<PathBuf, Listener>>> = LazyLock::new(Default::default);
    type Pause = Box<dyn FnOnce() + Send>;
    static PAUSES: LazyLock<Mutex<HashMap<PathBuf, Pause>>> = LazyLock::new(Default::default);

    /// Removes its pause if nothing ran it.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a Unix test pauses a trash operation")
    )]
    pub(crate) struct Pausing(PathBuf);

    impl Drop for Pausing {
        fn drop(&mut self) {
            PAUSES
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `pause` once, on the thread of the next sweep, empty trash or
    /// listing of `trash_dir` that has looked at an entry without the lock
    /// and found no delete in flight, before it reads the entry again.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a Unix test pauses a trash operation")
    )]
    pub(crate) fn after_look(trash_dir: &Path, pause: impl FnOnce() + Send + 'static) -> Pausing {
        PAUSES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trash_dir.to_path_buf(), Box::new(pause));
        Pausing(trash_dir.to_path_buf())
    }

    pub(super) fn looked(trash_dir: &Path) {
        let pause = PAUSES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(trash_dir);
        if let Some(pause) = pause {
            pause();
        }
    }

    static BIRTHS: LazyLock<Mutex<HashMap<PathBuf, Pause>>> = LazyLock::new(Default::default);

    /// Removes its pause if no birth ran it.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a Unix test pauses a birth")
    )]
    pub(crate) struct Birthing(PathBuf);

    impl Drop for Birthing {
        fn drop(&mut self) {
            BIRTHS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Run `pause` once, on the thread of the next reservation in
    /// `trash_dir`, right after it made its entry's folder: the entry is
    /// there with nothing in it, as a crash leftover is.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a Unix test pauses a birth")
    )]
    pub(crate) fn after_create(
        trash_dir: &Path,
        pause: impl FnOnce() + Send + 'static,
    ) -> Birthing {
        BIRTHS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trash_dir.to_path_buf(), Box::new(pause));
        Birthing(trash_dir.to_path_buf())
    }

    pub(super) fn created(trash_dir: &Path) {
        let pause = BIRTHS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(trash_dir);
        if let Some(pause) = pause {
            pause();
        }
    }

    /// Stops its listener when dropped.
    pub(crate) struct Listening(PathBuf);

    impl Drop for Listening {
        fn drop(&mut self) {
            LISTENERS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Call `on_wait` each time a thread working on `trash_dir` is about to
    /// wait for the lock.
    pub(crate) fn listen(trash_dir: &Path, on_wait: impl Fn() + Send + 'static) -> Listening {
        LISTENERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trash_dir.to_path_buf(), Box::new(on_wait));
        Listening(trash_dir.to_path_buf())
    }

    pub(super) fn waited(trash_dir: &Path) {
        if let Some(listener) = LISTENERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(trash_dir)
        {
            listener();
        }
    }
}

/// The record of a delete in flight, kept in `INTENT_FILE` from the moment
/// the entry is made until the delete has finished, so the replay at the
/// next open can finish or undo a delete the process did not live through.
/// On disk it is pretty JSON:
/// `{"version":1,"source_path":"a/b","tombstone":".chan-trash-del-<id>",
/// "trash_id":"<id>","mode":"same_device","created_at":<unix secs>}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeleteIntent {
    /// Always [`INTENT_VERSION`] when written; another value is refused on
    /// read.
    pub(crate) version: u32,
    /// The workspace-relative path being deleted, in the
    /// `fs_ops::rel_path_text` spelling.
    pub(crate) source_path: String,
    /// The hidden name the source takes in its own folder while it moves:
    /// `TOMBSTONE_PREFIX` plus `trash_id`.
    pub(crate) tombstone: String,
    /// The id of the entry this file sits in.
    pub(crate) trash_id: String,
    /// Whether the move stays on one device or crosses devices.
    pub(crate) mode: IntentMode,
    /// Unix seconds when the intent was first written.
    pub(crate) created_at: i64,
}

impl DeleteIntent {
    /// The intent of a delete of `source_path` into the entry `trash_id`,
    /// moving as `mode` says, stamped now.
    pub(crate) fn new(trash_id: &str, source_path: &str, mode: IntentMode) -> Self {
        Self {
            version: INTENT_VERSION,
            source_path: source_path.to_string(),
            tombstone: format!("{TOMBSTONE_PREFIX}{trash_id}"),
            trash_id: trash_id.to_string(),
            mode,
            created_at: now_secs(),
        }
    }
}

/// How a delete in flight moves its source into the trash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntentMode {
    /// One rename takes the source into the entry.
    SameDevice,
    /// The source is copied into the trash and then removed.
    CrossDevice,
}

/// Marker file naming an entry that holds the only copy of a user's
/// content and has no meta.json. Written when the same-fs move already
/// took the content out of the workspace, the meta write then failed,
/// and putting the content back failed too. The sweep reclaims any
/// meta-less entry as a crash leftover; this one is not, so the marker
/// makes the sweep skip it and the body names the path it came from for
/// a manual recovery. Emptying the trash skips it too: only `purge_one`,
/// asked for this entry's id, deletes it.
const RECOVERY_MARKER: &str = "recover-me.txt";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Meta {
    /// POSIX-style relative path from the workspace root the entry came
    /// from. Used as the restore destination.
    original_path: String,
    /// Unix seconds at the time of soft-delete.
    deleted_at: i64,
    /// True iff the trashed item is a directory.
    is_dir: bool,
    /// File length, or summed lengths for a directory tree.
    size: u64,
}

/// One trash entry returned to callers, with its original path and deletion metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashEntry {
    pub id: String,
    pub original_path: String,
    pub deleted_at: i64,
    pub is_dir: bool,
    pub size: u64,
}

/// Move `src_abs` (an absolute path inside the workspace) into the trash
/// at `trash_dir`, recording `original_rel` as the restore target.
///
/// Same-fs path: one atomic `rename`. Cross-fs path: copy, write
/// meta, then remove the source (so a failure to delete the source
/// leaves a complete trash entry the user can purge or restore from).
pub fn move_into(trash_dir: &Path, src_abs: &Path, original_rel: &str, is_dir: bool) -> Result<()> {
    let (_, entry_dir) = reserve_entry(trash_dir)?;
    let payload = entry_dir.join("payload");

    let size = if is_dir {
        dir_size(src_abs).unwrap_or(0)
    } else {
        fs::symlink_metadata(src_abs).map(|m| m.len()).unwrap_or(0)
    };

    if fs::rename(src_abs, &payload).is_ok() {
        // Atomic same-fs move. Source is gone; payload is in place, and it
        // is now the only copy. The meta write is the one step left that
        // can fail (ENOSPC for its temp file, EACCES / EIO on the entry
        // dir), and a bare `?` here would return "delete failed" to the
        // caller while leaving the content in a meta-less entry the next
        // sweep reclaims. Put it back instead.
        if let Err(error) = write_meta(&entry_dir, original_rel, size, is_dir) {
            match fs::rename(&payload, src_abs) {
                Ok(()) => {
                    // Nothing moved, so leave nothing behind either.
                    let _ = fs::remove_dir_all(&entry_dir);
                }
                Err(undo) => {
                    tracing::error!(
                        payload = %payload.display(),
                        source = %src_abs.display(),
                        %undo,
                        "trash: meta write failed and the payload could not be \
                         moved back; entry kept for manual recovery"
                    );
                    mark_for_recovery(&entry_dir, src_abs);
                }
            }
            return Err(error);
        }
        return Ok(());
    }

    // Cross-fs fallback. Copy first, fsync the copied bytes so a
    // crash after `write_meta` cannot leave a "complete" trash entry
    // pointing at non-durable payload bytes, then write meta, then
    // drop source. `fs::copy` does not fsync; without the explicit
    // sync, the meta atomic_write only guarantees the meta itself.
    if is_dir {
        copy_dir(src_abs, &payload)?;
        fs_ops::sync_tree(&payload)?;
    } else {
        fs::copy(src_abs, &payload)?;
        fs_ops::sync_file(&payload)?;
    }
    write_meta(&entry_dir, original_rel, size, is_dir)?;
    if is_dir {
        fs::remove_dir_all(src_abs)?;
    } else {
        fs::remove_file(src_abs)?;
    }
    Ok(())
}

pub fn list(trash_dir: &Path) -> Result<Vec<TrashEntry>> {
    let mut out = Vec::new();
    let rd = match fs::read_dir(trash_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for entry in rd.flatten() {
        // A delete in flight may already have its meta.json; it is not an
        // entry to show until the delete is done.
        if is_in_flight(&entry.path()) {
            continue;
        }
        #[cfg(test)]
        birth_waits::looked(trash_dir);
        let id = entry.file_name().to_string_lossy().into_owned();
        let meta_path = entry.path().join("meta.json");
        // Half-written or corrupt entries are silently skipped here;
        // sweep_expired's mtime-blind cleanup catches them later.
        let raw = match fs::read(&meta_path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let meta: Meta = match serde_json::from_slice(&raw) {
            Ok(m) => m,
            Err(_) => continue,
        };
        // The first look can predate the entry's intent: an entry being
        // born has neither, and its delete can reach its meta.json before
        // this read. An intent seen now, after the meta, is that delete.
        if is_in_flight(&entry.path()) {
            continue;
        }
        out.push(TrashEntry {
            id,
            original_path: meta.original_path,
            deleted_at: meta.deleted_at,
            is_dir: meta.is_dir,
            size: meta.size,
        });
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.deleted_at));
    Ok(out)
}

/// Summary of a successful `restore`: what came out of the trash
/// and where it now lives. The caller (`Workspace::trash_restore`) uses
/// this to drive a graph + search re-index of the restored subtree
/// without re-reading meta.json or re-walking from the trash side.
#[derive(Debug, Clone)]
pub struct RestoredEntry {
    /// Workspace-relative POSIX path the entry was restored to.
    pub rel_path: String,
    /// Whether the restored entry is a directory subtree.
    pub is_dir: bool,
}

/// Move the entry `id` back to the path it came from. An entry whose delete
/// is still in flight is `TrashEntryNotFound`, as a missing one is, and is
/// left as it was: its `meta.json` and then its intent are read under the
/// lock of entry births, so an entry being born is read once its intent has
/// landed.
///
/// The payload goes back by one rename. Where that is refused, as it is
/// between two filesystems, the payload is made again at the path by a
/// copy: folders, regular files with their permission bits,
/// and, on Unix, symlinks as symlinks, each folder given its permission bits
/// once what it holds is made. The copy is synced, and only then is the
/// payload removed. An entry that cannot be made again (a FIFO, a socket or
/// a device, a symlink off Unix, or any failure of the copy) is the answer
/// and keeps the trash entry whole: nothing of the payload is removed. What
/// the copy made before it stopped stays at the path, so a second restore
/// answers `TrashOccupied` until that partial copy is moved away or removed.
pub fn restore(
    trash_dir: &Path,
    workspace_root: &Path,
    workspace_root_canon: &Path,
    id: &str,
) -> Result<RestoredEntry> {
    let entry_dir = trash_dir.join(id);
    let meta_path = entry_dir.join("meta.json");
    let raw = {
        let _births = hold_entry_births(trash_dir);
        let raw = match fs::read(&meta_path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ChanError::TrashEntryNotFound(id.to_string()));
            }
            Err(e) => return Err(e.into()),
        };
        if is_in_flight(&entry_dir) {
            return Err(ChanError::TrashEntryNotFound(id.to_string()));
        }
        raw
    };
    let meta: Meta = serde_json::from_slice(&raw).map_err(|e| ChanError::TrashCorrupt {
        id: id.to_string(),
        message: format!("meta decode: {e}"),
    })?;

    let payload = entry_dir.join("payload");
    if fs::symlink_metadata(&payload).is_err() {
        return Err(ChanError::TrashCorrupt {
            id: id.to_string(),
            message: "payload missing".into(),
        });
    }

    // The leaf doesn't exist yet (we're restoring), so the strict
    // resolve canonicalizes the deepest existing ancestor. That's
    // enough to catch mid-path symlinks pointing outside the workspace.
    // The Workspace caller passes its cached canonical root so we don't
    // re-canonicalize on every restore.
    let dest = fs_ops::resolve_safe_strict_canon(
        workspace_root,
        workspace_root_canon,
        &meta.original_path,
    )?;
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(ChanError::TrashOccupied(meta.original_path.clone()));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(test)]
    let renamed = !restore_copies::forced(trash_dir) && fs::rename(&payload, &dest).is_ok();
    #[cfg(not(test))]
    let renamed = fs::rename(&payload, &dest).is_ok();
    if !renamed {
        // Cross-fs again: copy, fsync, then drop the trash payload.
        // Without the fsync, a crash between copy and remove can
        // leave a non-durable destination plus a still-present trash
        // entry. With it, the destination is durable; if the remove
        // races a crash the trash entry survives but the destination
        // is intact (next list will show TrashOccupied if the user
        // tries to re-restore, prompting a manual purge).
        match copy_payload(&payload, &dest)? {
            Made::Folder => {
                fs_ops::sync_tree(&dest)?;
                // The payload keeps the modes of the folders it holds, and
                // a read-only one refuses the removal of what is in it.
                remove_stage_tree(&payload)?;
            }
            Made::File => {
                fs_ops::sync_file(&dest)?;
                fs::remove_file(&payload)?;
            }
            Made::Symlink => fs::remove_file(&payload)?,
        }
    }

    // Drop the now-empty entry. Best-effort; sweep cleans leftovers.
    let _ = fs::remove_file(&meta_path);
    let _ = fs::remove_dir(&entry_dir);
    Ok(RestoredEntry {
        rel_path: meta.original_path,
        is_dir: meta.is_dir,
    })
}

/// Permanently delete the entry `id`, an entry marked for recovery
/// included. An entry whose delete is still in flight is
/// `TrashEntryNotFound`, as a missing one is, and is left as it was: the
/// entry and then its intent are looked at under the lock of entry births,
/// so an entry being born is looked at once its intent has landed.
pub fn purge_one(trash_dir: &Path, id: &str) -> Result<()> {
    let entry_dir = trash_dir.join(id);
    {
        let _births = hold_entry_births(trash_dir);
        match fs::symlink_metadata(&entry_dir) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ChanError::TrashEntryNotFound(id.to_string()))
            }
            Err(e) => return Err(e.into()),
        }
        if is_in_flight(&entry_dir) {
            return Err(ChanError::TrashEntryNotFound(id.to_string()));
        }
    }
    fs::remove_dir_all(&entry_dir)?;
    Ok(())
}

/// What emptying a trash did.
///
/// Named counts rather than a tuple: both are `usize`, and a caller that
/// swapped them would tell the user their only copy was deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashEmptyReport {
    /// Entries permanently deleted.
    pub removed: usize,
    /// Entries left in place because they carry `RECOVERY_MARKER`: each
    /// holds the only copy of a file, so it is deleted only by id through
    /// `purge_one`.
    pub kept_for_recovery: usize,
}

/// Permanently delete every trash entry except the ones marked for
/// recovery, which an "empty trash" must not reach (see
/// `RECOVERY_MARKER`), and the ones whose delete is still in flight (see
/// `INTENT_FILE`), which belong to that delete. An entry in flight is left
/// as it was and counted in neither field; it is not a failure either.
///
/// Errs when nothing was removed and at least one entry refused, so a
/// fully failed empty cannot read as a successful one. A partial failure
/// returns Ok with the refused entries logged and counted in neither
/// field.
pub fn purge_all(trash_dir: &Path) -> Result<TrashEmptyReport> {
    let rd = match fs::read_dir(trash_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(TrashEmptyReport::default()),
        Err(e) => return Err(e.into()),
    };
    let mut removed = 0usize;
    let mut kept_for_recovery = 0usize;
    let mut failed = 0usize;
    let mut last_err: Option<std::io::Error> = None;
    for entry in rd.flatten() {
        // A delete in flight is passed by without the lock; any other look
        // taken here may predate a birth, so the decision is taken again
        // under the lock.
        if is_in_flight(&entry.path()) {
            continue;
        }
        #[cfg(test)]
        birth_waits::looked(trash_dir);
        match settle(trash_dir, &entry.path()) {
            Settled::InFlight => continue,
            Settled::Marked => {
                kept_for_recovery += 1;
                continue;
            }
            Settled::Free(_) => {}
        }
        match fs::remove_dir_all(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => {
                failed += 1;
                tracing::warn!(?e, path = ?entry.path(), "purge_all: failed to remove entry");
                last_err = Some(e);
            }
        }
    }
    if removed == 0 && failed > 0 {
        // Total failure: the trash is unchanged and the caller's UX
        // ("trash emptied") would be a lie. Surface the last error.
        return Err(ChanError::io_with_context(
            last_err.expect("a failed purge records its last error"),
            format!("purge_all: 0 of {failed} entries removed; last error"),
        ));
    }
    Ok(TrashEmptyReport {
        removed,
        kept_for_recovery,
    })
}

/// Best-effort sweep: drop entries whose `deleted_at + retention_secs`
/// is in the past, plus any entry whose meta is missing or corrupt
/// (those are crash leftovers, not user content). Entries marked for
/// recovery and entries whose delete is still in flight are never dropped,
/// however old or meta-less they are.
pub fn sweep_expired(trash_dir: &Path, retention_secs: i64) -> Result<()> {
    let rd = match fs::read_dir(trash_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let cutoff = now_secs() - retention_secs;
    let expired = |meta: &Option<Meta>| meta.as_ref().is_none_or(|meta| meta.deleted_at <= cutoff);
    for entry in rd.flatten() {
        let entry_dir = entry.path();
        // Each look without the lock only ever keeps an entry: one holding
        // the only copy of a user's file is never junk, however meta-less it
        // looks; a delete in flight belongs to its delete, or to the replay
        // at the next open; an entry that has not expired stays.
        if is_marked_for_recovery(&entry_dir) || is_in_flight(&entry_dir) {
            continue;
        }
        if !expired(&read_meta(&entry_dir)) {
            continue;
        }
        #[cfg(test)]
        birth_waits::looked(trash_dir);
        // Expired, or with a missing or corrupt meta (a half-written entry):
        // reclaimed only once the reads under the lock agree, since the
        // looks above may predate a delete's birth.
        if let Settled::Free(meta) = settle(trash_dir, &entry_dir) {
            if expired(&meta) {
                let _ = fs::remove_dir_all(&entry_dir);
            }
        }
    }
    Ok(())
}

/// The entry's `meta.json`, when it reads and parses.
fn read_meta(entry_dir: &Path) -> Option<Meta> {
    let raw = fs::read(entry_dir.join("meta.json")).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// What the trash may do with an entry, as [`settle`] read it.
enum Settled {
    /// A delete is in flight: the entry is its delete's, or the replay's.
    InFlight,
    /// The entry holds the only copy of a file and has no delete in flight.
    Marked,
    /// Neither: the entry is the trash's, with its `meta.json` when that
    /// reads.
    Free(Option<Meta>),
}

/// Read the entry `entry_dir` of `trash_dir` under the lock of entry births
/// ([`ENTRY_BIRTHS`]): its intent, then its `meta.json`, then its intent
/// again and its marker. An intent found by either read is a delete in
/// flight. The first read is what makes the `meta.json` mean something: a
/// delete writes its `meta.json` and only then unlinks its marker and its
/// intent, with no lock, so a missing `meta.json` read before the intent
/// could be followed by that whole tail, and the entry of a finished delete
/// would read as one with no `meta.json`, no intent and no marker, which is
/// what the sweep reclaims as junk. With the intent absent first, no delete
/// owns the entry and none will (see [`ENTRY_BIRTHS`]), so the `meta.json`
/// read after it is final; the second read of the intent leaves that to no
/// argument. Whatever it answers holds once the lock is released.
fn settle(trash_dir: &Path, entry_dir: &Path) -> Settled {
    let _births = hold_entry_births(trash_dir);
    if is_in_flight(entry_dir) {
        return Settled::InFlight;
    }
    let meta = read_meta(entry_dir);
    #[cfg(test)]
    birth_waits::looked(trash_dir);
    if is_in_flight(entry_dir) {
        Settled::InFlight
    } else if is_marked_for_recovery(entry_dir) {
        Settled::Marked
    } else {
        Settled::Free(meta)
    }
}

/// Hoist complete entries out of a nested bucket (`trash_dir/<bucket>/<id>`)
/// up into `trash_dir` itself, where the flat contract puts them.
///
/// Older releases discarded drafts into a `drafts/` bucket nested inside
/// the workspace trash root. The sweep reads such a bucket as one
/// meta-less junk entry and reclaims it wholesale (see the layout note
/// above), so any complete entries still inside are rescued here BEFORE
/// the first sweep runs. Entries move under their existing id (suffixed
/// on collision); children without a parsable meta.json stay behind and
/// are reclaimed with the bucket by the next sweep, exactly as junk
/// always is.
pub(crate) fn hoist_nested_entries(trash_dir: &Path, bucket: &str) -> Result<()> {
    let bucket_dir = trash_dir.join(bucket);
    let rd = match fs::read_dir(&bucket_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in rd.flatten() {
        let entry_dir = entry.path();
        let complete = fs::read(entry_dir.join("meta.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Meta>(&b).ok())
            .is_some();
        if !complete {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let mut dest = trash_dir.join(&id);
        let mut n = 1u32;
        while fs::symlink_metadata(&dest).is_ok() {
            dest = trash_dir.join(format!("{id}-{n}"));
            n += 1;
        }
        if let Err(error) = fs::rename(&entry_dir, &dest) {
            tracing::warn!(entry = %entry_dir.display(), %error, "failed to hoist nested trash entry");
        }
    }
    // An emptied bucket disappears now; one still holding junk is left
    // for the sweep, which reclaims it as the meta-less entry it is.
    let _ = fs::remove_dir(&bucket_dir);
    Ok(())
}

/// Folder of a workspace's metadata root, `trash-staging/`, that holds a
/// cross-device delete's copy under `<id>/` while it is made: beside the
/// trash rather than in it, so no sweep reads it as an entry.
pub(crate) const STAGING_DIR: &str = "trash-staging";

/// The staging folder ([`STAGING_DIR`]) of the workspace whose metadata root
/// is `metadata_root`.
pub(crate) fn staging_root(metadata_root: &Path) -> PathBuf {
    metadata_root.join(STAGING_DIR)
}

/// What [`replay_intents`] did with one entry whose delete was in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayOutcome {
    /// Nothing of the source had moved: the entry and its staging folder
    /// are removed.
    Discarded { id: String },
    /// An empty folder under the hidden name beside a source still at its
    /// name, a device probe the process did not live to remove, is removed,
    /// then the entry and its staging folder.
    ProbeRemoved { id: String },
    /// The source was under the hidden name: it is back at `path`, its own
    /// path or the first free name beside it, and the entry and its staging
    /// folder are removed.
    Returned { id: String, path: String },
    /// The source was in the entry: the entry is an ordinary trash entry now.
    Finished { id: String },
    /// Left as it was, for the reason given, which is logged.
    Left { id: String, reason: String },
}

/// Finish or undo, at open, every delete the process did not live through:
/// each entry of `trash_dir` that still holds its `INTENT_FILE`. Called with
/// the workspace's writer lock held and before anything else reads the
/// trash. User-tree entries move only through `root`, the workspace root's
/// capability, in the folder that holds the source's name; `staging_root`
/// is the workspace's [`staging_root`].
///
/// With P the entry's `payload`, M its `meta.json` and T an entry under the
/// hidden name beside the source, the tests run in this order:
///
/// - An intent that cannot be read, names another entry, or names a path
///   that is not a workspace path: the entry is left, logged.
/// - P, looked at in the entry alone: the source moved into the entry. One
///   case comes first: a P that is a second name of a file at the source's
///   name, or at a name beside it, is what a refused delete's way back left
///   when the process died between its link and its unlink
///   ([`unlink_returned_payload`]); that P is unlinked, and the entry is
///   read on as one with no P. Otherwise, when
///   M is missing or does not parse, it is written again from the intent's
///   path and the payload, `is_dir` from its `lstat` and `size` from
///   [`dir_size`] or its length (this walk of a payload runs only here, at
///   open, for a delete that was interrupted). One that cannot be written
///   leaves the entry, logged.
///   - On one device the marker goes; one that cannot leaves the intent
///     too, so the next open sees the entry again. Then any T gets a visible
///     name, the source's own or the first free one beside it
///     ([`settle_hidden`]), and the intent goes. None of this needs the
///     source's folder: where that folder or T cannot be reached, it is
///     logged and the intent goes all the same. A T that is there and
///     cannot be given a visible name keeps the intent, which is all that
///     names it, for the next open.
///   - Across devices T is the original
///     ([`crate::workspace::replay_staged`]): the temporaries a copy again
///     left beside the copies go first, by this delete's own prefix and
///     never a name the staged file lists; where the staged file reads, T
///     is checked against it and the copy by the identities and both
///     SHA-256 digests, with no second copy taken, and what checks out is
///     removed bottom-up under the identity checks a live removal makes, a
///     file or a symlink an interrupted removal left under its private
///     name settled in its turn (unlinked where the check proved it the
///     entry copied, anything else given its name back; one that cannot be
///     settled leaves everything, logged, so it is never left hidden with
///     no intent to name it); what remains of T, all of it where the staged
///     file does not read, gets the first free name beside the source's,
///     never the source's own. Then the payload is measured to its last
///     entry ([`payload_size_exact`]), and where M records another size (a
///     copy again changed it and no release wrote it down) M is written
///     again with that size and the deletion time it had; a payload that
///     cannot be read whole, or an M that cannot be written, leaves
///     everything, M as it is, logged. Then the marker goes, and the
///     intent. A source's folder that is
///     gone, or is no longer a folder, ends the same way, the copy
///     restorable and the hidden name's last path logged, since the
///     original went wherever its folder did. Where the source's folder
///     cannot be opened for another reason or T cannot be given a visible
///     name, everything is left, logged.
/// - No P: nothing of the source is in the entry, whatever M says. A root
///   that is not available, or a source whose folder cannot be opened,
///   leaves the entry, logged.
///   - No T: nothing moved; the entry is discarded.
///   - T an empty folder and the source's name taken: the device probe of a
///     planned delete, removed by a nonrecursive `rmdir`; then the entry is
///     discarded.
///   - T otherwise: T goes back to the source's name by a move that refuses
///     an existing one, else to the first free name beside it
///     ([`move_to_free_name`]); then the entry is discarded. Neither works:
///     everything is left, logged. A name that already holds T itself, by
///     identity, is where a put back that died between its link and its
///     unlink left it: T is unlinked and that name is the answer.
///
/// An entry is discarded, with its folder under `staging_root`, only while
/// it holds nothing but its intent, its marker, its staged file, an empty
/// `probe` folder and the temporaries an atomic write of those files left
/// when the process died inside it ([`reservation_leftovers`]); anything
/// else in it (a `payload`, a `meta.json` with no payload, a private name
/// the no-replace fallback left) is kept with the intent, and the entry is
/// left, logged.
///
/// Then each folder of `staging_root` whose entry holds no intent is
/// removed ([`reclaim_stages`]). Nothing here fails an open: every refusal
/// is logged and named in the answer, one outcome per entry with an
/// intent.
pub(crate) fn replay_intents(
    trash_dir: &Path,
    staging_root: &Path,
    root: &RootedFs,
) -> Vec<ReplayOutcome> {
    let mut outcomes = Vec::new();
    if let Ok(entries) = fs::read_dir(trash_dir) {
        for entry in entries.flatten() {
            let entry_dir = entry.path();
            if !is_in_flight(&entry_dir) {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            let outcome = replay_one(&entry_dir, &id, staging_root, root);
            match &outcome {
                ReplayOutcome::Left { id, reason } => {
                    tracing::warn!(%id, %reason, "trash: an interrupted delete was left as it was");
                }
                outcome => tracing::info!(?outcome, "trash: replayed an interrupted delete"),
            }
            outcomes.push(outcome);
        }
    }
    reclaim_stages(trash_dir, staging_root);
    outcomes
}

/// Remove each folder of `staging_root` whose entry in `trash_dir` holds no
/// delete intent: the stage of a delete refused or given up, which nothing
/// will read again. A delete makes its stage only after its intent has
/// landed, so a stage being made is never taken. A folder that cannot be
/// removed is logged and left for the next call.
pub(crate) fn reclaim_stages(trash_dir: &Path, staging_root: &Path) {
    let Ok(staged) = fs::read_dir(staging_root) else {
        return;
    };
    for stage in staged.flatten() {
        let intent = trash_dir.join(stage.file_name()).join(INTENT_FILE);
        if fs::symlink_metadata(&intent).is_ok() {
            continue;
        }
        if let Err(error) = remove_stage_tree(&stage.path()) {
            tracing::warn!(
                stage = %stage.path().display(),
                %error,
                "trash: could not remove a staging folder with no delete in flight"
            );
        }
    }
}

/// Remove the stage `stage`, or the folder a trash entry holds as its
/// payload, whole; one already gone is fine. A stage keeps the modes of the
/// folders it copied, and so does the payload it becomes, so where a
/// read-only folder refuses the removal of what it holds, every folder of
/// the tree is given its owner's write bit (the tree is chan's own) and the
/// removal is tried once more.
pub(crate) fn remove_stage_tree(stage: &Path) -> io::Result<()> {
    #[cfg(test)]
    tree_walks::record(stage);
    match fs::remove_dir_all(stage) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => remove_writable(stage, error),
        _ => Ok(()),
    }
}

/// The second try of [`remove_stage_tree`], after `refused`: every folder of
/// `stage` made writable by its owner, then the stage removed whole.
#[cfg(unix)]
fn remove_writable(stage: &Path, refused: io::Error) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut folders = vec![stage.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let meta = match fs::symlink_metadata(&folder) {
            Ok(meta) if meta.is_dir() => meta,
            _ => continue,
        };
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            fs::set_permissions(&folder, fs::Permissions::from_mode(mode | 0o700))?;
        }
        if let Ok(children) = fs::read_dir(&folder) {
            folders.extend(
                children
                    .flatten()
                    .filter(|child| child.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|child| child.path()),
            );
        }
    }
    match fs::remove_dir_all(stage) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::debug!(%refused, "trash: a stage refused its first removal");
            Err(error)
        }
        _ => Ok(()),
    }
}

/// Off Unix a stage keeps no modes of its own: `refused` is the answer.
#[cfg(not(unix))]
fn remove_writable(_stage: &Path, refused: io::Error) -> io::Result<()> {
    Err(refused)
}

/// [`replay_intents`] for the entry `entry_dir`, whose id is `id`.
fn replay_one(entry_dir: &Path, id: &str, staging_root: &Path, root: &RootedFs) -> ReplayOutcome {
    let left = |reason: String| ReplayOutcome::Left {
        id: id.to_string(),
        reason,
    };
    let intent = match read_intent(entry_dir) {
        Ok(Some(intent)) => intent,
        Ok(None) => return left("its delete intent is gone".into()),
        Err(error) => return left(format!("its delete intent cannot be read: {error}")),
    };
    // The hidden name is only ever this entry's own: an intent that names
    // any other is not acted on.
    if intent.trash_id != id || intent.tombstone != format!("{TOMBSTONE_PREFIX}{id}") {
        return left("its delete intent names another entry".into());
    }
    let rel_path = match root.rel(&intent.source_path) {
        Ok(rel_path) => rel_path,
        Err(error) => return left(format!("its source is not a workspace path: {error}")),
    };
    let tombstone = Path::new(&intent.tombstone);
    match is_present(fs::symlink_metadata(entry_dir.join(PAYLOAD)).map(drop)) {
        Ok(true) => match unlink_returned_payload(entry_dir, root, &rel_path) {
            // The payload was one of two names of a file whose way back
            // had reached its visible name: with the entry's name gone,
            // nothing of the source is in the entry, as below.
            Ok(true) => {}
            Ok(false) => return finish_moved(entry_dir, id, &intent, root, &rel_path),
            Err(error) => return left(format!("its payload cannot be unlinked: {error}")),
        },
        Ok(false) => {}
        Err(error) => return left(format!("its payload cannot be looked at: {error}")),
    }

    if let Err(error) = root.ensure_root_available() {
        return left(format!("the workspace root is not available: {error}"));
    }
    let (parent, leaf) = match root.removal_parent(&rel_path) {
        Ok(found) => found,
        Err(error) => return left(format!("the source's folder cannot be opened: {error}")),
    };
    let has_tombstone = match is_present(parent.symlink_metadata(tombstone).map(drop)) {
        Ok(has_tombstone) => has_tombstone,
        Err(error) => return left(format!("its hidden name cannot be looked at: {error}")),
    };
    let discard = |outcome: ReplayOutcome| match discard_entry(entry_dir, staging_root, id) {
        Ok(true) => outcome,
        Ok(false) => left(format!(
            "the entry holds more than its reservation, kept after: {outcome:?}"
        )),
        Err(error) => left(format!("the entry cannot be removed: {error}")),
    };
    if !has_tombstone {
        return discard(ReplayOutcome::Discarded { id: id.to_string() });
    }
    if parent.symlink_metadata(leaf).is_ok() && parent.remove_dir(tombstone).is_ok() {
        return discard(ReplayOutcome::ProbeRemoved { id: id.to_string() });
    }
    match move_to_free_name(&parent, tombstone, &parent, leaf) {
        Ok(placed) => {
            let path = placed_path(&rel_path, &placed);
            discard(ReplayOutcome::Returned {
                id: id.to_string(),
                path,
            })
        }
        Err(error) => left(format!("its source cannot leave the hidden name: {error}")),
    }
}

/// Whether the payload of `entry_dir` was a file on its way back to a
/// visible name that a refused delete had already linked there, at the
/// source's name or beside it, when the process died before the payload's
/// own name was removed ([`linked_free_name`]): that name is removed here,
/// which is all that was left of the move, and the file is where the refusal
/// put it. `Ok(false)` is any other payload, and a source's folder that
/// cannot be reached, which leaves the payload to be finished as a delete.
/// So is the payload of an entry that holds a `meta.json`: a way back runs
/// only before one lands or once a refused one is unlinked, so with it the
/// delete had happened, and a second name of its payload beside the
/// source's is a hard link the user made, not a file put back.
fn unlink_returned_payload(entry_dir: &Path, root: &RootedFs, rel_path: &Path) -> io::Result<bool> {
    if fs::symlink_metadata(entry_dir.join("meta.json")).is_ok() {
        return Ok(false);
    }
    let Ok((parent, leaf)) = root
        .ensure_root_available()
        .and_then(|()| root.removal_parent(rel_path))
    else {
        return Ok(false);
    };
    let entry = cap_std::fs::Dir::open_ambient_dir(entry_dir, cap_std::ambient_authority())?;
    if linked_free_name(&entry, Path::new(PAYLOAD), &parent, leaf).is_none() {
        return Ok(false);
    }
    entry.remove_file(PAYLOAD)?;
    Ok(true)
}

/// The part of [`replay_one`] for an entry the source moved into: its
/// `meta.json` written again when missing or unreadable, then, for a delete
/// on one device, the marker removed and any entry left under the hidden
/// name given a visible name, and for a cross-device delete its original
/// settled ([`crate::workspace::replay_staged`]) and its `meta.json`
/// written once more, keeping its deletion time, where the payload's size
/// is no longer the one it records, before the marker goes; the intent
/// removed last.
fn finish_moved(
    entry_dir: &Path,
    id: &str,
    intent: &DeleteIntent,
    root: &RootedFs,
    rel_path: &Path,
) -> ReplayOutcome {
    let left = |reason: String| ReplayOutcome::Left {
        id: id.to_string(),
        reason,
    };
    let crossed = intent.mode == IntentMode::CrossDevice;
    let payload = entry_dir.join(PAYLOAD);
    let published = read_meta(entry_dir);
    if published.is_none() {
        let (is_dir, size) = match payload_measure(&payload) {
            Ok(measured) => measured,
            Err(error) => return left(format!("its payload cannot be read: {error}")),
        };
        if let Err(error) = write_meta(entry_dir, &intent.source_path, size, is_dir) {
            return left(format!("its meta.json cannot be written: {error}"));
        }
    }
    if crossed {
        // Everything stays, the marker included, until the original has left
        // the hidden name: the next open comes back to it.
        if let Err(error) =
            crate::workspace::replay_staged(root, rel_path, Path::new(&intent.tombstone), entry_dir)
        {
            return left(format!(
                "its original cannot leave the hidden name: {error}"
            ));
        }
        // A copy again changes the size of the payload, and only the
        // release of a live removal writes that down. The entry stays in
        // flight until its meta.json says what the payload holds.
        if let Some(meta) = published {
            let size = match payload_size_exact(&payload) {
                Ok(size) => size,
                Err(error) => return left(format!("its payload cannot be measured: {error}")),
            };
            if size != meta.size {
                if let Err(error) = write_meta_at(
                    entry_dir,
                    &meta.original_path,
                    size,
                    meta.is_dir,
                    meta.deleted_at,
                ) {
                    return left(format!("its meta.json cannot be written again: {error}"));
                }
            }
        }
        if let Err(error) = clear_marker(entry_dir) {
            return left(format!("its marker cannot be removed: {error}"));
        }
    } else {
        // The marker goes before the intent: an entry that keeps its marker
        // keeps its intent too, so the next open comes back to it.
        if let Err(error) = clear_marker(entry_dir) {
            return left(format!("its marker cannot be removed: {error}"));
        }
        match settle_hidden(root, rel_path, Path::new(&intent.tombstone)) {
            Ok(()) => {}
            Err(Unsettled::Unreached(error)) => tracing::warn!(
                %id,
                %error,
                "trash: the hidden name beside a finished delete could not be looked at"
            ),
            // The intent is all that names the hidden name: it stays while
            // an entry sits there, and the next open tries again. Until it
            // can, the delete stays in flight, its entry unlisted, though
            // the payload is whole: every open says so.
            Err(Unsettled::Refused(error)) => {
                return left(format!(
                    "an entry under its hidden name cannot be given a visible name, \
                     which keeps the finished delete unlisted: {error}"
                ))
            }
        }
    }
    match clear_intent(entry_dir) {
        Ok(()) => ReplayOutcome::Finished { id: id.to_string() },
        Err(error) => left(format!("its delete intent cannot be removed: {error}")),
    }
}

/// Whether the payload at `payload` is a folder, looked at without
/// following it, and its size as `meta.json` records one: the summed
/// lengths of the regular files under a folder ([`dir_size`]), or the
/// length of anything else.
fn payload_measure(payload: &Path) -> io::Result<(bool, u64)> {
    let meta = fs::symlink_metadata(payload)?;
    if meta.is_dir() {
        Ok((true, dir_size(payload).unwrap_or(0)))
    } else {
        Ok((false, meta.len()))
    }
}

/// The size `meta.json` records for the payload at `payload`, read to the
/// last entry: the length of a file, or the summed lengths of every regular
/// file under a folder, no link followed. Unlike [`dir_size`], which counts
/// what it can for an entry that has no `meta.json` yet, any entry that
/// cannot be read is the error: a size that is to replace one already
/// recorded must not be a part of it.
fn payload_size_exact(payload: &Path) -> io::Result<u64> {
    let meta = fs::symlink_metadata(payload)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    #[cfg(test)]
    tree_walks::record(payload);
    let mut total = 0u64;
    let mut folders = vec![payload.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let meta = entry.path().symlink_metadata()?;
            if meta.is_dir() {
                folders.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

/// Why [`settle_hidden`] left an entry under a hidden name.
enum Unsettled {
    /// The root, the source's folder or the hidden name could not be
    /// reached: nothing is known to be there.
    Unreached(ChanError),
    /// An entry is there and no visible name could be given to it.
    Refused(io::Error),
}

/// Give whatever is under the hidden name `tombstone` beside the source at
/// `rel_path` a visible name, the source's own or the first free one beside
/// it, so nothing of the user's stays hidden; nothing under it is answered
/// `Ok` as well. Nothing is compared or removed. It serves a delete on one
/// device, which moved its source whole, so what is there is an entry
/// something else put there.
fn settle_hidden(
    root: &RootedFs,
    rel_path: &Path,
    tombstone: &Path,
) -> std::result::Result<(), Unsettled> {
    let (parent, leaf) = root
        .ensure_root_available()
        .and_then(|()| root.removal_parent(rel_path))
        .map_err(Unsettled::Unreached)?;
    match parent.symlink_metadata(tombstone) {
        Ok(_) => move_to_free_name(&parent, tombstone, &parent, leaf)
            .map(drop)
            .map_err(Unsettled::Refused),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Unsettled::Unreached(ChanError::Io(error.to_string()))),
    }
}

/// The source paths of the deletes in `trash_dir` that have not finished
/// and whose source is in the folder `folder` or in a folder under it,
/// sorted and each once. Such a delete keeps what is left of its source
/// under its hidden name in the folder that holds that source, and only its
/// intent says where: the replay at the next open settles it there
/// ([`replay_intents`]), so a move or a delete of a folder above it, which
/// would take the hidden name where the intent does not look, is the
/// caller's to refuse until then.
///
/// A delete has not finished while its entry holds an intent that reads
/// ([`read_intent`]) and names that entry, and either the entry holds its
/// [`PAYLOAD`] or something is under the hidden name in the folder that
/// holds the source, reached through `root`; neither look follows a link.
/// An intent with neither is a reservation that has moved nothing and does
/// not count, so a delete that is only reserved holds no folder back. A
/// delete on one device counts as one across devices does. Folders are
/// matched by component with ASCII case folded
/// ([`path_under`](crate::workspace::path_under)); the root folder never
/// is, so a source at the top of the workspace never counts and an empty
/// `folder` matches nothing.
///
/// The trash folder is listed once, a missing one holding no entry, and
/// `cancelled` is asked before each entry ([`ChanError::Cancelled`] on a
/// yes). A listing that fails is the error. An entry that cannot be looked
/// at, or whose intent does not read or names another entry, is skipped and
/// logged at debug. Nothing is changed and no lock is taken.
pub(crate) fn unfinished_under(
    trash_dir: &Path,
    root: &RootedFs,
    folder: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<String>> {
    let mut unfinished = Vec::new();
    if folder.trim_end_matches('/').is_empty() {
        return Ok(unfinished);
    }
    let entries = match fs::read_dir(trash_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(unfinished),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "trash: an entry the look for unfinished deletes could not read is skipped"
                );
                continue;
            }
        };
        let entry_dir = entry.path();
        let id = entry.file_name().to_string_lossy().into_owned();
        let intent = match read_intent(&entry_dir) {
            Ok(Some(intent)) => intent,
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(
                    %id,
                    %error,
                    "trash: an intent that does not read is skipped by the look for unfinished \
                     deletes"
                );
                continue;
            }
        };
        if intent.trash_id != id || intent.tombstone != format!("{TOMBSTONE_PREFIX}{id}") {
            tracing::debug!(
                %id,
                "trash: an intent that names another entry is skipped by the look for unfinished \
                 deletes"
            );
            continue;
        }
        let source_folder = intent
            .source_path
            .rsplit_once('/')
            .map_or("", |(source_folder, _)| source_folder);
        if source_folder.is_empty() || !crate::workspace::path_under(source_folder, folder) {
            continue;
        }
        match source_moved(&entry_dir, root, &intent) {
            Ok(true) => unfinished.push(intent.source_path),
            Ok(false) => {}
            Err(error) => tracing::debug!(
                %id,
                %error,
                "trash: an entry the look for unfinished deletes could not look at is skipped"
            ),
        }
    }
    unfinished.sort();
    unfinished.dedup();
    Ok(unfinished)
}

/// Whether anything of the source of `intent`, the delete of the entry
/// `entry_dir`, has moved ([`unfinished_under`]): its [`PAYLOAD`] in the
/// entry, or anything under its hidden name in the folder that holds the
/// source, reached through `root`. Neither look follows a link.
fn source_moved(entry_dir: &Path, root: &RootedFs, intent: &DeleteIntent) -> Result<bool> {
    if is_present(fs::symlink_metadata(entry_dir.join(PAYLOAD)).map(drop))? {
        return Ok(true);
    }
    let rel_path = root.rel(&intent.source_path)?;
    let (parent, _) = root.removal_parent(&rel_path)?;
    Ok(is_present(
        parent.symlink_metadata(&intent.tombstone).map(drop),
    )?)
}

/// Whether a look found its entry: `NotFound` is `false`, and any other
/// error is answered.
fn is_present(looked: io::Result<()>) -> io::Result<bool> {
    match looked {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The workspace path `placed` names for the source at `rel_path`.
fn placed_path(rel_path: &Path, placed: &FreeName) -> String {
    match placed {
        FreeName::AtName => fs_ops::rel_path_text(rel_path),
        FreeName::Beside(leaf) => fs_ops::rel_path_text(&rel_path.with_file_name(leaf)),
    }
}

/// Discard the entry `entry_dir` of a delete whose source never moved into
/// it, and its folder `staging_root/<id>`, only while the entry holds
/// nothing but what its reservation put there ([`reservation_leftovers`]):
/// `Ok(false)`, with nothing removed, when it holds anything else.
fn discard_entry(entry_dir: &Path, staging_root: &Path, id: &str) -> io::Result<bool> {
    let Some(leftovers) = reservation_leftovers(entry_dir)? else {
        return Ok(false);
    };
    remove_stage_tree(&staging_root.join(id))?;
    remove_reservation(entry_dir, &leftovers)?;
    Ok(true)
}

/// Discard the entry `entry_dir` of a delete whose source never moved into
/// it, only while it holds nothing but what its reservation put there
/// ([`reservation_leftovers`]): `Ok(false)`, with nothing removed, when it
/// holds anything else. An entry already gone is `Ok(true)`.
pub(crate) fn discard_reservation(entry_dir: &Path) -> io::Result<bool> {
    let Some(leftovers) = reservation_leftovers(entry_dir)? else {
        return Ok(false);
    };
    remove_reservation(entry_dir, &leftovers)?;
    Ok(true)
}

/// Whether the entry `entry_dir` holds nothing but what a delete's
/// reservation puts there before anything of its source moves: its
/// `INTENT_FILE`, `RECOVERY_MARKER` and [`STAGED_FILE`], each a regular
/// file, an empty [`PROBE`] folder, and regular files named as a temporary
/// `fs_ops::atomic_write` leaves when the process dies inside a write of one
/// of those files ([`fs_ops::is_atomic_write_leftover`]), which holds bytes
/// of chan's own and nothing of the source. Answers the names of those
/// temporaries, or `None` where the entry holds anything else: a `payload`,
/// a `meta.json`, or any other name, such as a private one the no-replace
/// fallback leaves when it cannot finish putting a moved file back, may be
/// the only copy of a user's file. An entry already gone holds nothing.
fn reservation_leftovers(entry_dir: &Path) -> io::Result<Option<Vec<std::ffi::OsString>>> {
    let children = match fs::read_dir(entry_dir) {
        Ok(children) => children,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        Err(error) => return Err(error),
    };
    let mut leftovers = Vec::new();
    for child in children {
        let child = child?;
        let kind = child.file_type()?;
        let name = child.file_name();
        let ours = match name.to_str() {
            Some(INTENT_FILE | RECOVERY_MARKER | STAGED_FILE) => kind.is_file(),
            Some(PROBE) => kind.is_dir() && fs::read_dir(child.path())?.next().is_none(),
            Some(other) if fs_ops::is_atomic_write_leftover(other) => {
                leftovers.push(name.clone());
                kind.is_file()
            }
            _ => false,
        };
        if !ours {
            return Ok(None);
        }
    }
    Ok(Some(leftovers))
}

/// Remove what [`reservation_leftovers`] allowed, each by its own name
/// (`leftovers` the temporaries it found), and then the entry by `rmdir`,
/// so anything put there since the look stays, in the entry, and fails the
/// `rmdir`. The marker goes before the intent: a process that dies between
/// the two leaves the intent alone, which the replay at the next open
/// discards, where the marker alone would read as an entry kept for
/// recovery with nothing in it, which nothing but a purge by id removes.
fn remove_reservation(entry_dir: &Path, leftovers: &[std::ffi::OsString]) -> io::Result<()> {
    match fs::remove_dir(entry_dir.join(PROBE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    remove_if_present(&entry_dir.join(STAGED_FILE))?;
    for leftover in leftovers {
        remove_if_present(&entry_dir.join(leftover))?;
    }
    remove_if_present(&entry_dir.join(RECOVERY_MARKER))?;
    #[cfg(test)]
    reservation_faults::between_unlinks(entry_dir)?;
    remove_if_present(&entry_dir.join(INTENT_FILE))?;
    match fs::remove_dir(entry_dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A failure a test injects between the two last unlinks of a discarded
/// reservation ([`remove_reservation`]), standing in for a process that
/// dies there. Keyed by the entry, and answered once.
#[cfg(test)]
pub(crate) mod reservation_faults {
    use std::collections::HashSet;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    static ARMED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

    /// Fail the next discard of the reservation whose entry is `entry_dir`
    /// between its two last unlinks.
    pub(crate) fn arm(entry_dir: &Path) {
        ARMED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entry_dir.to_path_buf());
    }

    pub(super) fn between_unlinks(entry_dir: &Path) -> io::Result<()> {
        if ARMED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(entry_dir)
        {
            return Err(io::Error::other("injected failure between two unlinks"));
        }
        Ok(())
    }
}

/// True for an entry whose payload is the only surviving copy of a file.
/// Neither the sweep nor an "empty trash" may delete it; see
/// `RECOVERY_MARKER`.
fn is_marked_for_recovery(entry_dir: &Path) -> bool {
    entry_dir.join(RECOVERY_MARKER).exists()
}

/// Flag an entry whose payload is the only surviving copy so the sweep
/// leaves it alone, and record where it came from. Best-effort: the same
/// filesystem trouble that broke the meta write can break this too, and
/// the `tracing::error!` above is what the operator actually reads.
fn mark_for_recovery(entry_dir: &Path, src_abs: &Path) {
    let body = format!(
        "chan could not finish moving this file to the trash, and could not \
         put it back.\nThe only copy is the `payload` next to this file.\nIt \
         came from: {}\n",
        src_abs.display()
    );
    if let Err(error) = fs::write(entry_dir.join(RECOVERY_MARKER), body) {
        tracing::error!(
            entry = %entry_dir.display(),
            %error,
            "trash: could not write the recovery marker; the sweep will reclaim this entry"
        );
    }
}

/// True for an entry whose delete is still in flight: its `INTENT_FILE`
/// exists (looked at without following a link). Only a successful look
/// counts; an entry whose intent cannot be looked at is treated as an
/// ordinary entry, whose own reads then fail the same way.
fn is_in_flight(entry_dir: &Path) -> bool {
    fs::symlink_metadata(entry_dir.join(INTENT_FILE)).is_ok()
}

/// Write `intent` to `entry_dir`'s `INTENT_FILE` as pretty JSON, through
/// `fs_ops::atomic_write`: a synced temporary renamed over any earlier
/// intent, then, on Unix, the entry folder synced, so a reader sees the old
/// record or the new one, never part of either.
pub(crate) fn write_intent(entry_dir: &Path, intent: &DeleteIntent) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(intent).map_err(|e| ChanError::Io(e.to_string()))?;
    fs_ops::atomic_write(&entry_dir.join(INTENT_FILE), &bytes)
}

/// Read `entry_dir`'s `INTENT_FILE`: `None` when there is none. An intent
/// that is present but cannot be read, does not parse, or carries a
/// `version` other than [`INTENT_VERSION`] is an error (`TrashCorrupt`
/// naming the entry for the last two), for the caller to log and leave the
/// entry alone: it is never a reason to delete anything.
pub(crate) fn read_intent(entry_dir: &Path) -> Result<Option<DeleteIntent>> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let raw = match fs::read(entry_dir.join(INTENT_FILE)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let corrupt = |message: String| ChanError::TrashCorrupt {
        id: entry_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        message,
    };
    // The version is read on its own first, so a layout this build does
    // not know is refused by its number rather than by whichever field it
    // happens to lack.
    let version = serde_json::from_slice::<Version>(&raw)
        .map_err(|e| corrupt(format!("delete intent decode: {e}")))?
        .version;
    if version != INTENT_VERSION {
        return Err(corrupt(format!("unknown delete intent version {version}")));
    }
    serde_json::from_slice(&raw)
        .map(Some)
        .map_err(|e| corrupt(format!("delete intent decode: {e}")))
}

/// Write `RECOVERY_MARKER` into the entry of a delete in flight, saying
/// that chan was moving `source_rel` to the trash and that the `payload`
/// beside it, when there is one, may be the only copy. The marker keeps the
/// entry from any sweep or empty that does not know the intent, so it is
/// written durably, as the intent is, and a failure is returned rather than
/// logged: the caller refuses the delete instead of going on with an entry
/// nothing protects.
pub(crate) fn mark_in_flight(entry_dir: &Path, source_rel: &str) -> Result<()> {
    let body = format!(
        "chan was moving this path to the trash.\nThe `payload` next to this \
         file, when there is one, may be the only copy.\nIt came from: \
         {source_rel}\n"
    );
    fs_ops::atomic_write(&entry_dir.join(RECOVERY_MARKER), body.as_bytes())
}

/// Remove `entry_dir`'s `RECOVERY_MARKER`; one already gone is fine.
pub(crate) fn clear_marker(entry_dir: &Path) -> io::Result<()> {
    remove_if_present(&entry_dir.join(RECOVERY_MARKER))
}

/// Remove `entry_dir`'s `INTENT_FILE`, handing the entry back to the
/// ordinary trash operations; one already gone is fine.
pub(crate) fn clear_intent(entry_dir: &Path) -> io::Result<()> {
    remove_if_present(&entry_dir.join(INTENT_FILE))
}

/// Remove `entry_dir`'s `meta.json`; one already gone is fine.
pub(crate) fn clear_meta(entry_dir: &Path) -> io::Result<()> {
    remove_if_present(&entry_dir.join("meta.json"))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub(crate) fn write_meta(
    entry_dir: &Path,
    original_rel: &str,
    size: u64,
    is_dir: bool,
) -> Result<()> {
    write_meta_at(entry_dir, original_rel, size, is_dir, now_secs())
}

/// [`write_meta`] with the deletion time given, in Unix seconds, for an
/// entry whose `meta.json` is written again and keeps the time it had.
pub(crate) fn write_meta_at(
    entry_dir: &Path,
    original_rel: &str,
    size: u64,
    is_dir: bool,
    deleted_at: i64,
) -> Result<()> {
    #[cfg(test)]
    let fail_after = record_test_meta_write(entry_dir)?;
    let meta = Meta {
        original_path: original_rel.to_string(),
        deleted_at,
        is_dir,
        size,
    };
    let bytes = serde_json::to_vec_pretty(&meta).map_err(|e| ChanError::Io(e.to_string()))?;
    fs_ops::atomic_write(&entry_dir.join("meta.json"), &bytes)?;
    #[cfg(test)]
    if fail_after {
        return Err(ChanError::Io(
            "injected failure after meta.json landed".into(),
        ));
    }
    Ok(())
}

fn allocate_id(trash_dir: &Path) -> Result<String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // 19 digits fits any date the i64-ns mtime convention can
    // produce (max ~2262), so lexicographic id sort tracks
    // chronological order for diagnostics. Suffix-retry covers the
    // rare same-nanosecond burst (and tests that mock time).
    let mut id = format!("{nanos:019}");
    let mut n = 1u32;
    while trash_dir.join(&id).exists() {
        id = format!("{nanos:019}-{n}");
        n += 1;
    }
    Ok(id)
}

/// Make a new, empty entry directory under `trash_dir` and answer its id and
/// path. The id comes from `allocate_id`, and the directory is taken by an
/// exclusive `create_dir`: when another removal took the same name between
/// the two, as two removals in the same nanosecond can, a fresh id is tried,
/// up to `RESERVE_ATTEMPTS` times, and the last `AlreadyExists` is the
/// answer after that. Any other failure to make the directory is answered at
/// once.
///
/// Each directory that gains a name here is synced before this answers:
/// `trash_dir` once the entry is made in it, and, where `trash_dir` or
/// folders above it were missing and are made, the folder above each one
/// made, up to one that already existed. The files a delete writes into the
/// entry are synced with the entry itself, so without this a power loss
/// could keep the user's tree changed by the delete while the entry, and
/// with it the intent and the payload, is gone. A failed sync is answered,
/// the entry removed again.
pub(crate) fn reserve_entry(trash_dir: &Path) -> Result<(String, PathBuf)> {
    make_folder_durably(trash_dir)?;
    let mut taken = None;
    for _ in 0..RESERVE_ATTEMPTS {
        let id = allocate_id(trash_dir)?;
        let entry_dir = trash_dir.join(&id);
        #[cfg(test)]
        reserve_collisions::before_create(trash_dir, &entry_dir);
        match fs::create_dir(&entry_dir) {
            Ok(()) => {
                #[cfg(test)]
                birth_waits::created(trash_dir);
                if let Err(error) = sync_folder(trash_dir) {
                    if let Err(cleanup) = fs::remove_dir(&entry_dir) {
                        tracing::warn!(
                            entry = %entry_dir.display(),
                            %cleanup,
                            "trash: an entry whose name could not be synced was left"
                        );
                    }
                    return Err(error);
                }
                return Ok((id, entry_dir));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => taken = Some(error),
            Err(error) => return Err(error.into()),
        }
    }
    Err(taken
        .expect("every failed attempt records its AlreadyExists")
        .into())
}

/// Make the folder `folder` where it is missing, with every missing folder
/// above it, each by `create_dir` from the top down, syncing the folder
/// above each one made (a folder another thread made meanwhile is synced
/// above all the same). A folder that exists, a symlink to one included, is
/// left as it is.
fn make_folder_durably(folder: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut look = folder;
    loop {
        match fs::symlink_metadata(look) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(look);
                look = look.parent().ok_or(error)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    for made in missing.into_iter().rev() {
        match fs::create_dir(made) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(above) = made.parent() {
            sync_folder(above)?;
        }
    }
    Ok(())
}

/// Sync the folder at `folder`, outside any workspace, through the
/// durability seam the tests observe.
fn sync_folder(folder: &Path) -> Result<()> {
    let dir = cap_std::fs::Dir::open_ambient_dir(folder, cap_std::ambient_authority())?;
    fs_ops::sync_dir_observed(&dir)
}

/// Collisions forced between `allocate_id` and the `create_dir` that takes
/// the id, the window another removal can win. Keyed by trash dir so
/// parallel tests do not see each other's; each forced collision makes the
/// chosen entry directory, with a file in it, just before
/// [`reserve_entry`] makes it.
#[cfg(test)]
pub(crate) mod reserve_collisions {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    thread_local! {
        static PENDING: RefCell<HashMap<PathBuf, usize>> = RefCell::new(HashMap::new());
    }

    /// Make the next `count` ids [`super::reserve_entry`] picks under
    /// `trash_dir` already taken when it tries to make them.
    pub(crate) fn force(trash_dir: &Path, count: usize) {
        PENDING.with(|pending| {
            pending.borrow_mut().insert(trash_dir.to_path_buf(), count);
        });
    }

    pub(super) fn before_create(trash_dir: &Path, entry_dir: &Path) {
        let collide = PENDING.with(|pending| {
            let mut pending = pending.borrow_mut();
            match pending.get_mut(trash_dir) {
                Some(left) if *left > 0 => {
                    *left -= 1;
                    true
                }
                _ => false,
            }
        });
        if collide {
            std::fs::create_dir(entry_dir).unwrap();
            std::fs::write(entry_dir.join("theirs"), b"another removal").unwrap();
        }
    }
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// What [`copy_payload`] made at its destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Made {
    Folder,
    File,
    Symlink,
}

/// Make the entry at `src`, a trash payload or an entry under one, again at
/// `dst`, by the kind an `lstat` of it reads: a folder with everything it
/// holds and then its permission bits (after its contents, so a read-only
/// folder is filled first), a regular file with its bytes and its permission
/// bits, a symlink as a symlink to the same target on Unix. Anything else
/// (a FIFO, a socket, a device, a symlink off Unix) is an `Io` error naming
/// it, as is any failure on the way; what was made before it stays at
/// `dst`, and nothing at `src` is touched. A folder's names are read before
/// any of them is copied, so the walk holds one open folder at a time
/// however deep the payload is.
fn copy_payload(src: &Path, dst: &Path) -> Result<Made> {
    let meta = fs::symlink_metadata(src)?;
    let kind = meta.file_type();
    if kind.is_dir() {
        #[cfg(test)]
        tree_walks::record(src);
        fs::create_dir(dst)?;
        let names = fs::read_dir(src)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        for name in names {
            copy_payload(&src.join(&name), &dst.join(&name))?;
        }
        #[cfg(unix)]
        fs::set_permissions(dst, meta.permissions())?;
        Ok(Made::Folder)
    } else if kind.is_file() {
        fs::copy(src, dst)?;
        Ok(Made::File)
    } else if kind.is_symlink() {
        copy_symlink(src, dst)?;
        Ok(Made::Symlink)
    } else {
        Err(ChanError::Io(format!(
            "{} is neither a folder, a regular file nor a symlink, and cannot be restored by a copy",
            src.display()
        )))
    }
}

/// Make the symlink at `src` again at `dst`, pointing where it points.
#[cfg(unix)]
fn copy_symlink(src: &Path, dst: &Path) -> Result<()> {
    std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
    Ok(())
}

/// Off Unix a symlink is not made again: making one asks a privilege the
/// process may not hold, and a copy of what it points to is another entry.
#[cfg(not(unix))]
fn copy_symlink(src: &Path, _dst: &Path) -> Result<()> {
    Err(ChanError::Io(format!(
        "{} is a symlink, which a restore by copy does not make again here",
        src.display()
    )))
}

/// Makes [`restore`] take its copy lane in a trash folder, as a rename
/// between two filesystems does, so a test reaches the lane on one.
#[cfg(test)]
pub(crate) mod restore_copies {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, PoisonError};

    static FORCED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

    /// Ends the forcing when dropped.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a Unix test forces the copy lane")
    )]
    pub(crate) struct Forced(PathBuf);

    impl Drop for Forced {
        fn drop(&mut self) {
            FORCED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Make every restore from `trash_dir` copy its payload, with no rename
    /// tried, until the guard drops.
    #[must_use = "restores copy until the guard drops"]
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a Unix test forces the copy lane")
    )]
    pub(crate) fn force(trash_dir: &Path) -> Forced {
        FORCED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(trash_dir.to_path_buf());
        Forced(trash_dir.to_path_buf())
    }

    pub(super) fn forced(trash_dir: &Path) -> bool {
        FORCED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(trash_dir)
    }
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(test)]
    tree_walks::record(src);
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir(&src_path, &dst_path)?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
        // Symlinks / FIFOs / sockets / devices inside a trashed
        // directory are dropped on the cross-fs path. chan-workspace
        // never creates them, and the same-fs rename path preserves
        // them anyway.
    }
    Ok(())
}

fn dir_size(path: &Path) -> Result<u64> {
    #[cfg(test)]
    tree_walks::record(path);
    let mut total = 0u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        // lstat (symlink_metadata), not metadata: the latter follows
        // symlinks. A user dir containing `link -> /` would otherwise
        // recurse outside the workspace and double-count the host fs.
        // chan-workspace never creates symlinks itself, but a third-party
        // tool inside the user's notes tree might.
        let meta = match entry.path().symlink_metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if meta.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()).unwrap_or(0));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

/// Counts of the trash's own tree walks, [`dir_size`], [`copy_dir`] and
/// [`copy_payload`], by
/// the folder each call starts from, recursive calls included, so a test can
/// show that an operation walked no tree of its workspace or its trash.
#[cfg(test)]
pub(crate) mod tree_walks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    static WALKS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

    pub(super) fn record(start: &Path) {
        *WALKS
            .lock()
            .unwrap()
            .entry(start.to_path_buf())
            .or_default() += 1;
    }

    /// How many walks started at `dir` or under it.
    pub(crate) fn under(dir: &Path) -> usize {
        WALKS
            .lock()
            .unwrap()
            .iter()
            .filter(|(start, _)| start.starts_with(dir))
            .map(|(_, count)| count)
            .sum()
    }
}

/// Fault injection for the one step of the rename lane that can fail
/// after the user's content has already left the workspace. Keyed by
/// trash dir so parallel tests do not see each other's injections; the
/// thread-local keeps a test's injection on the thread that made it.
#[cfg(test)]
#[derive(Default)]
struct TestMetaProbe {
    fail_next: bool,
    /// When set, the injected failure first recreates this path as a
    /// non-empty directory, so the undo rename cannot put the payload
    /// back and the recovery marker lane runs instead.
    block_undo_at: Option<std::path::PathBuf>,
    /// When set, the write lands first and the failure is answered after
    /// it, as a write whose closing directory sync fails would answer.
    after_landing: bool,
}

#[cfg(test)]
thread_local! {
    static TEST_META_PROBES: std::cell::RefCell<
        std::collections::HashMap<std::path::PathBuf, TestMetaProbe>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The injected failure for this meta.json write, if one is due: an error
/// before the write, or `Ok(true)` for one the write answers after landing.
#[cfg(test)]
fn record_test_meta_write(entry_dir: &Path) -> Result<bool> {
    let trash_dir = entry_dir.parent().unwrap_or(entry_dir).to_path_buf();
    let due = TEST_META_PROBES.with(|probes| {
        let mut probes = probes.borrow_mut();
        let probe = probes.get_mut(&trash_dir)?;
        if !probe.fail_next {
            return None;
        }
        probe.fail_next = false;
        Some((probe.block_undo_at.take(), probe.after_landing))
    });
    let Some((blocker, after_landing)) = due else {
        return Ok(false);
    };
    if let Some(path) = blocker {
        fs::create_dir_all(path.join("occupied")).unwrap();
    }
    if after_landing {
        return Ok(true);
    }
    Err(ChanError::Io("injected meta.json write failure".into()))
}

#[cfg(test)]
pub(crate) fn inject_test_meta_write_failure(trash_dir: &Path, block_undo_at: Option<&Path>) {
    TEST_META_PROBES.with(|probes| {
        probes.borrow_mut().insert(
            trash_dir.to_path_buf(),
            TestMetaProbe {
                fail_next: true,
                block_undo_at: block_undo_at.map(Path::to_path_buf),
                after_landing: false,
            },
        );
    });
}

/// [`inject_test_meta_write_failure`] for a write that lands its meta.json
/// and then answers the failure.
#[cfg(all(test, unix))]
pub(crate) fn inject_test_meta_failure_after_landing(
    trash_dir: &Path,
    block_undo_at: Option<&Path>,
) {
    TEST_META_PROBES.with(|probes| {
        probes.borrow_mut().insert(
            trash_dir.to_path_buf(),
            TestMetaProbe {
                fail_next: true,
                block_undo_at: block_undo_at.map(Path::to_path_buf),
                after_landing: true,
            },
        );
    });
}

/// Ids of the entries carrying `RECOVERY_MARKER`, sorted. `list` cannot
/// report them: a marked entry has no meta.json by construction.
#[cfg(test)]
pub(crate) fn recovery_marked_ids(trash_dir: &Path) -> Vec<String> {
    let mut ids: Vec<String> = match fs::read_dir(trash_dir) {
        Ok(rd) => rd
            .flatten()
            .filter(|entry| is_marked_for_recovery(&entry.path()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    ids.sort();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn ts() -> (TempDir, std::path::PathBuf) {
        let tmp = TempDir::new().unwrap();
        let trash = tmp.path().join("trash");
        (tmp, trash)
    }

    #[test]
    fn move_into_then_list_round_trips() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("a.md");
        std::fs::write(&src, b"hi").unwrap();
        let (_t, trash) = ts();
        move_into(&trash, &src, "a.md", false).unwrap();
        assert!(!src.exists(), "source should be moved");
        let entries = list(&trash).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, "a.md");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[0].size, 2);
    }

    #[test]
    fn restore_brings_file_back() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("notes/a.md");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"hello").unwrap();
        let (_t, trash) = ts();
        move_into(&trash, &src, "notes/a.md", false).unwrap();
        let id = list(&trash).unwrap()[0].id.clone();
        restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &id,
        )
        .unwrap();
        assert_eq!(std::fs::read(&src).unwrap(), b"hello");
        assert!(list(&trash).unwrap().is_empty());
    }

    #[test]
    fn restore_refuses_when_dest_exists() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("a.md");
        std::fs::write(&src, b"v1").unwrap();
        let (_t, trash) = ts();
        move_into(&trash, &src, "a.md", false).unwrap();
        std::fs::write(&src, b"v2").unwrap();
        let id = list(&trash).unwrap()[0].id.clone();
        let err = restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &id,
        )
        .unwrap_err();
        assert!(matches!(err, ChanError::TrashOccupied(_)));
        // Trash entry still present; user can purge or pick a new path.
        assert_eq!(list(&trash).unwrap().len(), 1);
        assert_eq!(std::fs::read(&src).unwrap(), b"v2");
    }

    #[test]
    fn move_into_recursive_directory() {
        let workspace = TempDir::new().unwrap();
        let dir = workspace.path().join("notes");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.md"), b"a").unwrap();
        std::fs::write(dir.join("sub/b.md"), b"bb").unwrap();
        let (_t, trash) = ts();
        move_into(&trash, &dir, "notes", true).unwrap();
        assert!(!dir.exists());
        let entries = list(&trash).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].size, 3); // 1 + 2 bytes
        let id = entries[0].id.clone();
        restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &id,
        )
        .unwrap();
        assert_eq!(std::fs::read(dir.join("a.md")).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.join("sub/b.md")).unwrap(), b"bb");
    }

    #[test]
    fn purge_one_removes_entry() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("a.md");
        std::fs::write(&src, b"x").unwrap();
        let (_t, trash) = ts();
        move_into(&trash, &src, "a.md", false).unwrap();
        let id = list(&trash).unwrap()[0].id.clone();
        purge_one(&trash, &id).unwrap();
        assert!(list(&trash).unwrap().is_empty());
        assert!(matches!(
            purge_one(&trash, &id).unwrap_err(),
            ChanError::TrashEntryNotFound(_)
        ));
    }

    #[test]
    fn purge_all_clears_everything() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        for i in 0..3 {
            let src = workspace.path().join(format!("f{i}.md"));
            std::fs::write(&src, b"x").unwrap();
            move_into(&trash, &src, &format!("f{i}.md"), false).unwrap();
        }
        assert_eq!(list(&trash).unwrap().len(), 3);
        assert_eq!(
            purge_all(&trash).unwrap(),
            TrashEmptyReport {
                removed: 3,
                kept_for_recovery: 0
            }
        );
        assert!(list(&trash).unwrap().is_empty());
    }

    #[test]
    fn sweep_drops_expired_entries() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("old.md");
        std::fs::write(&src, b"x").unwrap();
        let (_t, trash) = ts();
        move_into(&trash, &src, "old.md", false).unwrap();
        // Backdate the meta to before the cutoff.
        let id = list(&trash).unwrap()[0].id.clone();
        let meta_path = trash.join(&id).join("meta.json");
        let mut m: Meta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        m.deleted_at = now_secs() - TRASH_RETENTION_SECS - 1;
        fs::write(&meta_path, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();
        assert!(list(&trash).unwrap().is_empty());
    }

    #[test]
    fn sweep_reclaims_entry_with_missing_meta() {
        let (_t, trash) = ts();
        std::fs::create_dir_all(trash.join("orphan")).unwrap();
        std::fs::write(trash.join("orphan/payload"), b"junk").unwrap();
        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();
        assert!(!trash.join("orphan").exists());
    }

    #[test]
    fn hoist_rescues_nested_entries_before_the_sweep_reads_them_as_junk() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        // A complete entry inside a nested `drafts/` bucket, the layout
        // older releases wrote for discarded drafts.
        let src = workspace.path().join("untitled-1");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("draft.md"), b"# hello\n").unwrap();
        move_into(&trash.join("drafts"), &src, ".Drafts/untitled-1", true).unwrap();
        // Invisible to the flat lister while nested.
        assert!(list(&trash).unwrap().is_empty());

        hoist_nested_entries(&trash, "drafts").unwrap();

        let entries = list(&trash).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, ".Drafts/untitled-1");
        assert!(entries[0].is_dir);
        assert!(!trash.join("drafts").exists(), "emptied bucket removed");
        // The hoisted entry is a first-class citizen: the sweep keeps it.
        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();
        assert_eq!(list(&trash).unwrap().len(), 1);
        // And it restores through the normal lane.
        let restored = restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &entries[0].id,
        )
        .unwrap();
        assert_eq!(restored.rel_path, ".Drafts/untitled-1");
        assert_eq!(
            std::fs::read(workspace.path().join(".Drafts/untitled-1/draft.md")).unwrap(),
            b"# hello\n"
        );
    }

    #[test]
    fn hoist_suffixes_on_id_collision_and_leaves_junk_for_the_sweep() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        let src = workspace.path().join("a.md");
        std::fs::write(&src, b"flat").unwrap();
        move_into(&trash, &src, "a.md", false).unwrap();
        let flat_id = list(&trash).unwrap()[0].id.clone();
        // A nested entry whose id collides with the flat one, plus a
        // meta-less junk sibling.
        let nested = trash.join("drafts").join(&flat_id);
        std::fs::create_dir_all(nested.join("payload")).unwrap();
        std::fs::write(
            nested.join("meta.json"),
            serde_json::to_vec_pretty(&Meta {
                original_path: ".Drafts/untitled-1".into(),
                deleted_at: now_secs(),
                is_dir: true,
                size: 0,
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(trash.join("drafts/half-written")).unwrap();

        hoist_nested_entries(&trash, "drafts").unwrap();

        let mut paths: Vec<String> = list(&trash)
            .unwrap()
            .into_iter()
            .map(|e| e.original_path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![".Drafts/untitled-1".to_string(), "a.md".to_string()]
        );
        assert!(
            trash.join(format!("{flat_id}-1")).is_dir(),
            "collision suffixed"
        );
        // Junk stays behind for the sweep, which reclaims bucket and all.
        assert!(trash.join("drafts/half-written").is_dir());
        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();
        assert!(!trash.join("drafts").exists());
        assert_eq!(list(&trash).unwrap().len(), 2);
    }

    /// Every child of the trash root, entry dirs and leftovers alike.
    /// `list` only reports entries with a parsable meta.json, so it cannot
    /// see the orphan a half-written move leaves behind.
    fn entry_dirs(trash: &Path) -> Vec<std::path::PathBuf> {
        let mut out: Vec<_> = match std::fs::read_dir(trash) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(_) => Vec::new(),
        };
        out.sort();
        out
    }

    #[test]
    fn a_failed_meta_write_after_the_rename_puts_the_file_back() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("notes/keep.md");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"the only copy").unwrap();
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();

        inject_test_meta_write_failure(&trash, None);
        let err = move_into(&trash, &src, "notes/keep.md", false).unwrap_err();
        assert!(err.to_string().contains("injected"), "{err}");

        // The caller reported a failed delete, so the content has to still be
        // where the user left it. Without the undo it lives only under
        // trash/<id>/payload, in an entry with no meta.json.
        assert!(
            src.exists(),
            "source destroyed by a failed trash move; trash holds {:?}",
            entry_dirs(&trash)
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"the only copy");
        assert!(
            entry_dirs(&trash).is_empty(),
            "failed move left {:?} behind",
            entry_dirs(&trash)
        );
        // And the sweep, which reclaims any meta-less entry, has nothing to
        // destroy.
        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();
        assert_eq!(std::fs::read(&src).unwrap(), b"the only copy");
        assert!(list(&trash).unwrap().is_empty());
    }

    #[test]
    fn a_failed_meta_write_after_the_rename_puts_the_directory_back() {
        let workspace = TempDir::new().unwrap();
        let dir = workspace.path().join("notes");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.md"), b"a").unwrap();
        std::fs::write(dir.join("sub/b.md"), b"bb").unwrap();
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();

        inject_test_meta_write_failure(&trash, None);
        let err = move_into(&trash, &dir, "notes", true).unwrap_err();
        assert!(err.to_string().contains("injected"), "{err}");

        assert_eq!(
            std::fs::read(dir.join("a.md")).unwrap(),
            b"a",
            "subtree destroyed by a failed trash move; trash holds {:?}",
            entry_dirs(&trash)
        );
        assert_eq!(std::fs::read(dir.join("sub/b.md")).unwrap(), b"bb");
        assert!(entry_dirs(&trash).is_empty());
    }

    #[test]
    fn an_undo_that_also_fails_leaves_a_marker_the_sweep_respects() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("keep.md");
        std::fs::write(&src, b"the only copy").unwrap();
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();

        // The meta write fails AND the source path is occupied by a
        // non-empty directory before the undo runs, so the payload cannot
        // go back. The content now exists only under trash/.
        inject_test_meta_write_failure(&trash, Some(&src));
        let err = move_into(&trash, &src, "keep.md", false).unwrap_err();
        assert!(err.to_string().contains("injected"), "{err}");

        let entries = entry_dirs(&trash);
        assert_eq!(entries.len(), 1, "entry kept for manual recovery");
        let entry = &entries[0];
        assert_eq!(
            std::fs::read(entry.join("payload")).unwrap(),
            b"the only copy"
        );
        assert!(entry.join(RECOVERY_MARKER).exists(), "marker written");

        // Meta-less, so the lister ignores it; marked, so the sweep that
        // reclaims meta-less entries leaves it alone.
        assert!(list(&trash).unwrap().is_empty());
        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();
        assert_eq!(
            std::fs::read(entry.join("payload")).unwrap(),
            b"the only copy",
            "sweep destroyed the only remaining copy"
        );
    }

    #[test]
    fn purge_all_keeps_an_entry_marked_for_recovery() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        let ordinary = workspace.path().join("ordinary.md");
        std::fs::write(&ordinary, b"ordinary").unwrap();
        move_into(&trash, &ordinary, "ordinary.md", false).unwrap();
        let ordinary_id = list(&trash).unwrap()[0].id.clone();
        // The undo-also-failed lane, so this payload is the only copy.
        let keep = workspace.path().join("keep.md");
        std::fs::write(&keep, b"the only copy").unwrap();
        inject_test_meta_write_failure(&trash, Some(&keep));
        move_into(&trash, &keep, "keep.md", false).unwrap_err();
        let marked = recovery_marked_ids(&trash);
        assert_eq!(marked.len(), 1, "trash holds {:?}", entry_dirs(&trash));
        let payload = trash.join(&marked[0]).join("payload");

        let report = purge_all(&trash).unwrap();

        assert!(!trash.join(&ordinary_id).exists(), "ordinary entry removed");
        assert_eq!(
            std::fs::read(&payload).ok().as_deref(),
            Some(&b"the only copy"[..]),
            "empty trash destroyed the only remaining copy; trash holds {:?}",
            entry_dirs(&trash)
        );
        assert_eq!(recovery_marked_ids(&trash), marked, "marker kept");
        assert_eq!(
            report,
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 1
            }
        );
        // A second empty still keeps it.
        assert_eq!(
            purge_all(&trash).unwrap(),
            TrashEmptyReport {
                removed: 0,
                kept_for_recovery: 1
            }
        );

        // Deleting it takes its own explicit action, by id.
        purge_one(&trash, &marked[0]).unwrap();
        assert!(entry_dirs(&trash).is_empty());
    }

    #[test]
    fn restore_unknown_id_errors() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();
        let err = restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            "missing",
        )
        .unwrap_err();
        assert!(matches!(err, ChanError::TrashEntryNotFound(_)));
    }

    /// Every file below `dir` with its bytes, by path relative to `dir`, so
    /// a test can tell an entry was left exactly as it was.
    fn files_below(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let rel = path
                        .strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    out.push((rel, std::fs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    fn intent_for(trash_id: &str, source_path: &str, mode: IntentMode) -> DeleteIntent {
        DeleteIntent {
            version: INTENT_VERSION,
            source_path: source_path.to_string(),
            tombstone: format!("{TOMBSTONE_PREFIX}{trash_id}"),
            trash_id: trash_id.to_string(),
            mode,
            created_at: now_secs(),
        }
    }

    /// What an in-flight entry holds besides its intent.
    struct InFlight {
        marker: bool,
        payload: bool,
        meta_deleted_at: Option<i64>,
    }

    /// An entry whose delete is in flight for `source_rel`: an intent, plus
    /// what `with` asks for. Without the marker, nothing but the intent
    /// keeps the entry from the operations that reclaim or show it.
    fn in_flight_entry(trash: &Path, source_rel: &str, with: InFlight) -> (String, PathBuf) {
        let (id, entry_dir) = reserve_entry(trash).unwrap();
        let mut intent = intent_for(&id, source_rel, IntentMode::SameDevice);
        intent.created_at = now_secs() - TRASH_RETENTION_SECS - 1;
        write_intent(&entry_dir, &intent).unwrap();
        if with.marker {
            mark_in_flight(&entry_dir, source_rel).unwrap();
        }
        if with.payload {
            std::fs::write(entry_dir.join("payload"), b"in flight").unwrap();
        }
        if let Some(deleted_at) = with.meta_deleted_at {
            let meta = Meta {
                original_path: source_rel.to_string(),
                deleted_at,
                is_dir: false,
                size: 9,
            };
            std::fs::write(
                entry_dir.join("meta.json"),
                serde_json::to_vec_pretty(&meta).unwrap(),
            )
            .unwrap();
        }
        (id, entry_dir)
    }

    fn ordinary_entry(workspace: &Path, trash: &Path, name: &str) -> String {
        let src = workspace.join(name);
        std::fs::write(&src, b"ordinary").unwrap();
        move_into(trash, &src, name, false).unwrap();
        list(trash)
            .unwrap()
            .into_iter()
            .find(|entry| entry.original_path == name)
            .unwrap()
            .id
    }

    #[test]
    fn reserve_entry_takes_a_fresh_id_when_another_removal_took_its_first() {
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();
        reserve_collisions::force(&trash, 3);

        let (id, entry_dir) = reserve_entry(&trash).unwrap();

        assert_eq!(entry_dir, trash.join(&id));
        assert_eq!(
            std::fs::read_dir(&entry_dir).unwrap().count(),
            0,
            "a fresh, empty entry"
        );
        let taken: Vec<_> = entry_dirs(&trash)
            .into_iter()
            .filter(|dir| *dir != entry_dir)
            .collect();
        assert_eq!(taken.len(), 3, "trash holds {:?}", entry_dirs(&trash));
        for dir in taken {
            assert_eq!(
                std::fs::read(dir.join("theirs")).unwrap(),
                b"another removal",
                "another removal's entry left alone"
            );
        }
    }

    #[test]
    fn reserve_entry_answers_already_exists_once_every_attempt_is_taken() {
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();
        reserve_collisions::force(&trash, RESERVE_ATTEMPTS);

        let error = reserve_entry(&trash).unwrap_err();

        assert!(matches!(error, ChanError::Io(_)), "{error:?}");
        assert_eq!(entry_dirs(&trash).len(), RESERVE_ATTEMPTS);
    }

    #[test]
    fn move_into_round_trips_through_an_entry_taken_after_a_collision() {
        let workspace = TempDir::new().unwrap();
        let src = workspace.path().join("a.md");
        std::fs::write(&src, b"hello").unwrap();
        let (_t, trash) = ts();
        std::fs::create_dir_all(&trash).unwrap();
        reserve_collisions::force(&trash, 1);

        move_into(&trash, &src, "a.md", false).unwrap();

        let entries = list(&trash).unwrap();
        assert_eq!(entries.len(), 1);
        restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &entries[0].id,
        )
        .unwrap();
        assert_eq!(std::fs::read(&src).unwrap(), b"hello");
    }

    #[test]
    fn a_delete_intent_round_trips_with_its_exact_keys() {
        let (_t, trash) = ts();
        let (id, entry_dir) = reserve_entry(&trash).unwrap();
        assert_eq!(read_intent(&entry_dir).unwrap(), None, "no intent yet");
        for (mode, spelled) in [
            (IntentMode::SameDevice, "same_device"),
            (IntentMode::CrossDevice, "cross_device"),
        ] {
            let intent = intent_for(&id, "notes/a b", mode);
            write_intent(&entry_dir, &intent).unwrap();

            let raw: serde_json::Value =
                serde_json::from_slice(&std::fs::read(entry_dir.join(INTENT_FILE)).unwrap())
                    .unwrap();
            assert_eq!(
                raw,
                serde_json::json!({
                    "version": 1,
                    "source_path": "notes/a b",
                    "tombstone": format!(".chan-trash-del-{id}"),
                    "trash_id": id,
                    "mode": spelled,
                    "created_at": intent.created_at,
                })
            );
            assert_eq!(read_intent(&entry_dir).unwrap(), Some(intent));
        }
    }

    #[test]
    fn an_intent_that_is_not_version_one_reads_as_an_error() {
        let (_t, trash) = ts();
        let (id, entry_dir) = reserve_entry(&trash).unwrap();
        let mut future =
            serde_json::to_value(intent_for(&id, "a", IntentMode::SameDevice)).unwrap();
        future["version"] = 2.into();
        for raw in [
            serde_json::to_vec(&future).unwrap(),
            br#"{"version":2}"#.to_vec(),
            b"{\"version\":1,".to_vec(),
            br#"{"version":1,"source_path":"a"}"#.to_vec(),
        ] {
            std::fs::write(entry_dir.join(INTENT_FILE), &raw).unwrap();
            let error = read_intent(&entry_dir).unwrap_err();
            assert!(
                matches!(&error, ChanError::TrashCorrupt { id: named, .. } if *named == id),
                "{error:?} for {}",
                String::from_utf8_lossy(&raw)
            );
        }
        std::fs::write(
            entry_dir.join(INTENT_FILE),
            serde_json::to_vec(&future).unwrap(),
        )
        .unwrap();
        assert!(
            read_intent(&entry_dir)
                .unwrap_err()
                .to_string()
                .contains("unknown delete intent version 2"),
            "refused by its number"
        );
        // Nothing read it as a reason to remove anything.
        assert!(entry_dir.join(INTENT_FILE).exists());
    }

    #[test]
    fn mark_in_flight_writes_the_marker_and_clearing_twice_is_fine() {
        let (_t, trash) = ts();
        let (_, entry_dir) = reserve_entry(&trash).unwrap();
        write_intent(
            &entry_dir,
            &intent_for("x", "notes/a.md", IntentMode::SameDevice),
        )
        .unwrap();

        mark_in_flight(&entry_dir, "notes/a.md").unwrap();

        assert!(is_marked_for_recovery(&entry_dir));
        let body = std::fs::read_to_string(entry_dir.join(RECOVERY_MARKER)).unwrap();
        assert!(body.contains("moving this path to the trash"), "{body}");
        assert!(body.contains("may be the only copy"), "{body}");
        assert!(body.contains("It came from: notes/a.md"), "{body}");
        for _ in 0..2 {
            clear_marker(&entry_dir).unwrap();
            clear_intent(&entry_dir).unwrap();
        }
        assert!(!is_marked_for_recovery(&entry_dir));
        assert!(!is_in_flight(&entry_dir));
        assert_eq!(std::fs::read_dir(&entry_dir).unwrap().count(), 0);
    }

    #[test]
    fn mark_in_flight_returns_its_write_error() {
        let tmp = TempDir::new().unwrap();
        // A regular file where the entry's folder should be: no write under
        // it can succeed, whoever runs the test.
        let file = tmp.path().join("not-a-folder");
        std::fs::write(&file, b"file").unwrap();
        let entry_dir = file.join("entry");

        assert!(mark_in_flight(&entry_dir, "a.md").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"file");
    }

    #[test]
    fn the_sweep_keeps_an_entry_whose_delete_is_in_flight() {
        let (_t, trash) = ts();
        let expired = Some(now_secs() - TRASH_RETENTION_SECS - 1);
        let (_, meta_less) = in_flight_entry(
            &trash,
            "a.md",
            InFlight {
                marker: false,
                payload: true,
                meta_deleted_at: None,
            },
        );
        let (_, old_meta) = in_flight_entry(
            &trash,
            "b.md",
            InFlight {
                marker: false,
                payload: true,
                meta_deleted_at: expired,
            },
        );
        let before = [files_below(&meta_less), files_below(&old_meta)];

        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();

        assert_eq!(
            [files_below(&meta_less), files_below(&old_meta)],
            before,
            "the sweep reached a delete in flight"
        );
    }

    #[test]
    fn the_listing_passes_by_an_entry_whose_delete_is_in_flight() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        let ordinary = ordinary_entry(workspace.path(), &trash, "ordinary.md");
        in_flight_entry(
            &trash,
            "flying.md",
            InFlight {
                marker: true,
                payload: true,
                meta_deleted_at: Some(now_secs()),
            },
        );

        let ids: Vec<String> = list(&trash).unwrap().into_iter().map(|e| e.id).collect();

        assert_eq!(ids, [ordinary]);
    }

    #[test]
    fn restore_refuses_an_entry_whose_delete_is_in_flight() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        let (id, entry_dir) = in_flight_entry(
            &trash,
            "flying.md",
            InFlight {
                marker: true,
                payload: true,
                meta_deleted_at: Some(now_secs()),
            },
        );
        let before = files_below(&entry_dir);

        let error = restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &id,
        )
        .unwrap_err();

        assert!(
            matches!(&error, ChanError::TrashEntryNotFound(named) if *named == id),
            "{error:?}"
        );
        assert_eq!(files_below(&entry_dir), before, "payload untouched");
        assert!(!workspace.path().join("flying.md").exists());
    }

    #[test]
    fn purge_one_refuses_an_entry_whose_delete_is_in_flight() {
        let (_t, trash) = ts();
        let (id, entry_dir) = in_flight_entry(
            &trash,
            "flying.md",
            InFlight {
                marker: true,
                payload: true,
                meta_deleted_at: None,
            },
        );
        let before = files_below(&entry_dir);

        let error = purge_one(&trash, &id).unwrap_err();

        assert!(
            matches!(&error, ChanError::TrashEntryNotFound(named) if *named == id),
            "{error:?}"
        );
        assert_eq!(files_below(&entry_dir), before, "entry untouched");
    }

    #[test]
    fn purge_all_passes_by_an_entry_whose_delete_is_in_flight() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        let ordinary = ordinary_entry(workspace.path(), &trash, "ordinary.md");
        // One carries the marker it is written with, one has lost it: the
        // intent alone keeps either, and neither counts as kept for
        // recovery.
        let flying: Vec<PathBuf> = [true, false]
            .into_iter()
            .map(|marker| {
                in_flight_entry(
                    &trash,
                    "flying.md",
                    InFlight {
                        marker,
                        payload: true,
                        meta_deleted_at: None,
                    },
                )
                .1
            })
            .collect();
        let before: Vec<_> = flying.iter().map(|dir| files_below(dir)).collect();

        let report = purge_all(&trash).unwrap();

        assert_eq!(
            report,
            TrashEmptyReport {
                removed: 1,
                kept_for_recovery: 0
            }
        );
        assert!(!trash.join(&ordinary).exists(), "ordinary entry removed");
        let after: Vec<_> = flying.iter().map(|dir| files_below(dir)).collect();
        assert_eq!(after, before, "a delete in flight was reached");
        // Nothing left to remove is not a failure either.
        assert_eq!(purge_all(&trash).unwrap(), TrashEmptyReport::default());
    }

    /// A bare entry made while the test holds the lock of entry births, as a
    /// reservation makes its entry, is still there after a sweep and an
    /// empty trash that reach it from another thread meanwhile: each waits
    /// for the lock, and looks again once the entry has its intent and
    /// marker.
    #[test]
    fn an_entry_being_born_outlives_a_concurrent_sweep_and_empty() {
        use std::sync::mpsc;
        use std::time::Duration;
        for empty in [false, true] {
            let (_t, trash) = ts();
            std::fs::create_dir_all(&trash).unwrap();
            let (events, event) = mpsc::channel();
            std::thread::scope(|scope| {
                let births = hold_entry_births(&trash);
                let _listening = birth_waits::listen(&trash, {
                    let events = events.clone();
                    move || {
                        let _ = events.send("waited");
                    }
                });
                let (_, entry_dir) = reserve_entry(&trash).unwrap();
                std::fs::write(entry_dir.join(".chan-write-intent"), b"half").unwrap();
                let events = events.clone();
                let trash = &trash;
                scope.spawn(move || {
                    if empty {
                        purge_all(trash).unwrap();
                    } else {
                        sweep_expired(trash, 0).unwrap();
                    }
                    let _ = events.send("done");
                });

                let first = event.recv_timeout(Duration::from_secs(30)).unwrap();
                assert!(
                    entry_dir.is_dir(),
                    "empty {empty}: the bare entry was reclaimed"
                );
                assert_eq!(first, "waited", "empty {empty}");
                write_intent(&entry_dir, &intent_for("x", "a.md", IntentMode::SameDevice)).unwrap();
                mark_in_flight(&entry_dir, "a.md").unwrap();
                drop(births);
                assert_eq!(event.recv_timeout(Duration::from_secs(30)).unwrap(), "done");
                assert!(is_in_flight(&entry_dir), "empty {empty}");
            });
        }
    }

    #[test]
    fn a_legacy_entry_without_an_intent_reads_as_before() {
        let workspace = TempDir::new().unwrap();
        let (_t, trash) = ts();
        let kept = ordinary_entry(workspace.path(), &trash, "kept.md");
        let expired = ordinary_entry(workspace.path(), &trash, "expired.md");
        let meta_path = trash.join(&expired).join("meta.json");
        let mut meta: Meta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        meta.deleted_at = now_secs() - TRASH_RETENTION_SECS - 1;
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
        std::fs::create_dir_all(trash.join("half-written")).unwrap();
        std::fs::write(trash.join("half-written/payload"), b"junk").unwrap();

        let mut listed: Vec<String> = list(&trash).unwrap().into_iter().map(|e| e.id).collect();
        listed.sort();
        let mut both = vec![kept.clone(), expired.clone()];
        both.sort();
        assert_eq!(listed, both);

        sweep_expired(&trash, TRASH_RETENTION_SECS).unwrap();

        assert!(!trash.join(&expired).exists(), "expired entry swept");
        assert!(
            !trash.join("half-written").exists(),
            "meta-less entry reclaimed"
        );
        restore(
            &trash,
            workspace.path(),
            &workspace.path().canonicalize().unwrap(),
            &kept,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(workspace.path().join("kept.md")).unwrap(),
            b"ordinary"
        );
    }

    /// The look for deletes that have not finished under a folder counts an
    /// entry whose intent names it and whose source moved, by the folder
    /// that holds the source: a delete on one device with something under
    /// its hidden name in that folder, and one whose payload is in its
    /// entry. It skips an intent that does not parse, an intent alone with
    /// nothing moved and a source in another folder; a folder spelled in
    /// another case matches, a source's own path and the root match nothing,
    /// and a cancel is the answer.
    #[test]
    fn the_look_for_unfinished_deletes_counts_a_moved_source_by_its_folder() {
        let tmp = TempDir::new().unwrap();
        let (root, trash) = (tmp.path().join("root"), tmp.path().join("trash"));
        std::fs::create_dir_all(root.join("p/q")).unwrap();
        std::fs::create_dir_all(root.join("o")).unwrap();
        let fs = RootedFs::open(root.clone(), 1 << 20).unwrap();
        let moved = |payload: bool| InFlight {
            marker: true,
            payload,
            meta_deleted_at: None,
        };
        let (hidden, _) = in_flight_entry(&trash, "p/f", moved(false));
        std::fs::create_dir(root.join(format!("p/{TOMBSTONE_PREFIX}{hidden}"))).unwrap();
        in_flight_entry(&trash, "p/q/g", moved(true));
        in_flight_entry(&trash, "p/bare", moved(false));
        let (_, unparsable) = in_flight_entry(&trash, "p/h", moved(true));
        std::fs::write(unparsable.join(INTENT_FILE), b"{ not an intent").unwrap();
        in_flight_entry(&trash, "o/k", moved(true));
        let look = |folder: &str| unfinished_under(&trash, &fs, folder, &|| false).unwrap();
        let owned =
            |paths: &[&str]| -> Vec<String> { paths.iter().map(|path| path.to_string()).collect() };
        assert_eq!(
            (
                (look("p"), look("P"), look("p/q")),
                (look("o"), look("p/f"), look("")),
                matches!(
                    unfinished_under(&trash, &fs, "p", &|| true),
                    Err(ChanError::Cancelled)
                ),
            ),
            (
                (
                    owned(&["p/f", "p/q/g"]),
                    owned(&["p/f", "p/q/g"]),
                    owned(&["p/q/g"])
                ),
                (owned(&["o/k"]), owned(&[]), owned(&[])),
                true,
            ),
            "((p, P, p/q), (o, the source p/f, the root), cancelled)"
        );
    }
}

//! Live Excalidraw scene sessions: the server-side authority for
//! element-level collaborative drawing.
//!
//! One `SceneSession` per attached workspace-relative path. Clients
//! push `{elements, appState?, files?}` batches; the authority merges
//! each element through the pure last-writer-wins model in [`scene`]
//! and fans the accepted values to the OTHER attachments (the sender's
//! confirmation is its `push-ok`; unlike the doc route there is no
//! own-echo, because clients reconcile content instead of replaying an
//! update log). Scene pushes always merge: there is no version gate,
//! no push-stale, and no incremental catch-up; every (re)attach gets a
//! full snapshot, tombstones included, since scenes are small next to
//! keystroke logs.
//!
//! Fan-out uses one unbounded mpsc outbox per attachment, and every
//! server->client frame is enqueued while the session state lock is
//! held, so each socket sees a strict per-session FIFO. The wire
//! shapes come from `crate::path_gate::session::scene`, the single source
//! for the scene ws contract.
//!
//! While a session is live the server is the single writer to disk:
//! the flusher debounces dirty sessions to atomic CAS writes of the
//! scene file form. The reconciler adopts clean external writes
//! through the replace semantics and retains dirty divergence for
//! identity-aware resolution. Because a filesystem's mtime and
//! read-after-write cannot be trusted to identify our own flush echoes (network FUSE
//! mounts re-stamp mtime and serve stale/empty reads), the reconciler
//! also checks raw disk bytes against the session's
//! [`DiskEchoRing`] and defers suspicious fold-ins until a second
//! observation corroborates them, mirroring doc_sessions.
//!
//! State locks are std mutexes with short critical sections, never
//! held across await; lock order is registry map, then session state.
//! Each session additionally has an async `io_lock` serializing its
//! flush and reconcile disk IO end to end, acquired before any state
//! lock and held across those awaits; see the doc_sessions module doc
//! for the race it prevents.
//!
//! The recovery record follows the document sessions' rule: written or
//! removed only under the session's `record_lock`, after `io_lock` when both
//! are held, from the state captured under it, and loaded at the open of the
//! workspace before it serves a request; see the doc_sessions module doc.
//!
//! A drawing's session is built under its path's admission to the tenant's
//! path gate ([`PathGate`]), shared with the document registry, in the same
//! order: the tree, the sorted keys, the fences, then `io_lock`, the record
//! lock, the registry map and the session state. A prefix claim covering the
//! path refuses the admission until it lowers, and an admission that reaches
//! its deadline answers busy: the socket hears `path-busy` and dials again.
//!
//! A drawing's flush, record write, reconcile and close each hold a lease
//! covering its path from before `io_lock` to the end of their I/O, as a
//! document's do, a share of it going with the io guard into the write's
//! blocking job: the flusher's tick tries each path and leaves a busy one to
//! its next tick, the watcher's reconcile keeps its fold owed (`fold_owed`)
//! past the admission's deadline, a close is admitted as lifecycle work, and
//! a move's flag, flush and mark run under the move's own lease. A session a
//! move holds, by its flag or its mark, is left as it is by the tick, the
//! reaper and the reconcile, each after its own admission to the path, and an
//! attach that meets it answers busy.

mod movements;
pub mod scene;

pub(in crate::path_gate) use movements::SceneCarry;

use crate::path_gate::collab_sessions::CloseEnd;
use chan_library::StopKind;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chan_workspace::{
    semantic_write_budget, ChanError, FileStat, WatchEvent, WatchKind, Workspace, WorkspacePath,
    TEXT_WRITE_LIMIT,
};
use rand::RngCore;
use tokio::sync::{broadcast, mpsc, watch, Notify};

use crate::disk_echo::{content_hash, DiskEchoRing};
use crate::path_gate::collab_sessions::FlushWrite;
use crate::path_gate::collab_sessions::{
    drawing_disk, keep_notices, look_at_disk, ClosedSessions, DrawingDisk, DurableBaseline,
    FreezeHold, Freezes, HttpReadView, HttpWriteView, KeptNotice, MergeOutcome, RecoveryNotice,
    SessionConflict, SessionState, REMOVED_DISK_MARKER, UNREADABLE_DISK_MARKER,
};
pub(crate) use crate::path_gate::collab_sessions::{ChosenOver, HttpReplaceOutcome, Resolution};
use crate::path_gate::doc_sessions::recovery::{
    self, GoneFiles, RecoveryAuthority, RecoveryBaseline, RecoveryConflict, RecoveryKind,
    RecoveryRecord, RecoveryState,
};
use crate::path_gate::doc_sessions::Wait;
use crate::path_gate::doc_sessions::{
    read_cell, read_cell_once_let_go, sweep_record, CellRead, Destination, CELL_RETRY,
    STOP_CELL_WARN_AFTER,
};
use crate::path_gate::moves::boards::{Binding, Bindings, Board};
use crate::path_gate::moves::{path_presence, Presence};
use crate::path_gate::session::scene::{PeerSceneCursor, ServerFrame};
#[cfg(test)]
use crate::path_gate::witness::{self, Entry, Origin, Spawner};
use crate::path_gate::{self, Busy, Covered, Lease, Op, PathGate, Refused, Uncovered};
use crate::self_writes::{
    check_write_preconditions, LiveAuthority, SelfWrites, WritePreconditionError,
    WritePreconditions,
};
use scene::{Applied, Scene, SceneError};

/// A session's io lock, held under a share of the lease that covers the
/// session's path ([`SceneSession::lock_io`]), as a document session's is.
type IoGuard = Covered<crate::path_gate::collab_sessions::IoGuard>;

/// Debounce between a session turning dirty and its disk flush; parity
/// with the doc flusher and the SPA's classic autosave debounce.
const SCENE_FLUSH_DEBOUNCE: Duration = Duration::from_millis(800);

/// How long a fully detached session survives before the reaper drops
/// it. A browser reload reattaches well within the grace window (and
/// takes a snapshot either way; the grace mainly preserves tombstones
/// across quick reloads).
const SCENE_DETACH_GRACE: Duration = Duration::from_secs(30);

/// Flusher wake cadence; the debounce is measured against
/// `dirty_since`, the tick only bounds how late a flush can start.
const FLUSH_TICK: Duration = Duration::from_millis(200);

/// A divergent disk observation that cannot be verified as our own
/// echo must hold this long, unchanged, before the state machine
/// settles it; parity with doc_sessions.
const CORROBORATE_AFTER: Duration = Duration::from_millis(300);
static NEXT_CONFLICT_ID: AtomicU64 = AtomicU64::new(1);

/// A fresh versionNonce for server-side bumps, in Excalidraw's
/// `randomInteger` range `[0, 2^31)`.
fn fresh_nonce() -> u64 {
    (rand::thread_rng().next_u32() & 0x7fff_ffff) as u64
}

#[derive(Default)]
struct SceneMap {
    sessions: HashMap<String, Arc<SceneSession>>,
    boards: Bindings,
}

/// All live scene sessions, keyed by workspace-relative POSIX path.
pub struct SceneRegistry {
    sessions: Arc<Mutex<SceneMap>>,
    /// Wakes the flusher out of its tick sleep (detach and forced
    /// flushes want sub-tick latency).
    flush_wake: Notify,
    next_attach_id: AtomicU64,
    /// Detect a new path between a move's inventory check and its exclusive turn.
    registrations: AtomicU64,
    /// Held by a removal, a reset, an import and every close for its span,
    /// as the document registry's.
    freezes: Arc<Freezes>,
    /// The tenant's path gate, shared with the document registry and the
    /// files route.
    gate: Arc<PathGate>,
    /// What the open-time loads of recovery records recovered as a
    /// conflict or a draft, for the person to be told.
    notices: Mutex<Vec<KeptNotice>>,
    #[cfg(test)]
    read_gate: Mutex<Option<crate::path_gate::doc_sessions::RecordGate>>,
}

/// One live scene: the authority element state plus everything needed
/// to serve attaches, pushes, and the disk integration.
pub struct SceneSession {
    /// Workspace-relative POSIX path; the registry key.
    pub path: String,
    movement: Option<movements::Origin>,
    state: Mutex<SceneState>,
    /// Mirror of `state.attaches.len()` maintained on attach/detach,
    /// readable without the state lock.
    attach_count: AtomicUsize,
    /// Unix millis stamped when the last attachment dropped; 0 while
    /// attached. The reaper ages fully detached sessions from here.
    detached_at: AtomicI64,
    /// Set under the state lock by the reaper and `close_all`; a
    /// closed session accepts nothing and is (being) removed from the
    /// registry map.
    closed: AtomicBool,
    /// Serializes this session's disk IO: a flush (token capture
    /// through commit) and a reconcile (stat through merge) never
    /// interleave. Acquired before any state lock, held across the
    /// blocking-IO awaits; see the module doc. Shared so that the blocking
    /// job of a flush's file write owns its guard until the session has
    /// taken in the write.
    io_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes this session's recovery record: each write or removal and
    /// the capture that decides it. Taken after `io_lock` when both are held
    /// and before the state lock.
    record_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    fail_after_preflight: AtomicBool,
    #[cfg(test)]
    record_gate: Mutex<Option<crate::path_gate::doc_sessions::RecordGate>>,
    #[cfg(test)]
    write_gate: Mutex<Option<crate::path_gate::doc_sessions::RecordGate>>,
    #[cfg(test)]
    store_gate: Mutex<Option<crate::path_gate::doc_sessions::StoreGate>>,
    #[cfg(test)]
    resolve_gate: Mutex<Option<crate::path_gate::doc_sessions::RecordGate>>,
    #[cfg(test)]
    file_write_gate: Mutex<Option<crate::path_gate::doc_sessions::StoreGate>>,
}

struct AttachSink {
    client: Option<String>,
    outbox: mpsc::UnboundedSender<String>,
    window_id: String,
    fence: ReplaceFence,
}

/// Every HTTP replace marks all current attachments together, so a pending
/// or challenged attachment always refers to the session's latest replace.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplaceFence {
    Clear,
    Pending,
    Challenged,
}

struct CursorPos {
    window_id: String,
    x: f64,
    y: f64,
    tool: Option<String>,
    selected: Option<Vec<String>>,
}

struct SceneState {
    #[cfg(test)]
    replace_nonce: Option<u64>,
    /// Authority scene, tombstones included.
    scene: Scene,
    /// Semantic cap derived from the last durable file size. Legacy
    /// oversized scenes may shrink but cannot grow.
    write_budget: u64,
    /// Count of accepted mutations (pushes, replaces, disk merges that
    /// changed anything) since session creation. Informational on the
    /// wire; there is no rebase protocol.
    version: u64,
    /// Even a replace that leaves the version alone can discard an unseen
    /// addition. Its receipt must be distinct from the previous one.
    replace_id: u64,
    attaches: HashMap<u64, AttachSink>,
    cursors: HashMap<u64, CursorPos>,
    /// Explicit lifecycle state. Disk observations preserve the
    /// independent dirty clock; conflicts retain all three inputs and
    /// pause automatic writes.
    session_state: SessionState,
    /// Last canonical scene content known to have reached disk. This
    /// remains unchanged while observations or conflicts are pending.
    baseline: DurableBaseline,
    /// Skip the debounce on the next flusher pass (detach, forced
    /// flush).
    flush_now: bool,
    /// The record does not hold the session's state: an edit or a change
    /// of state since the last record capture, or a record write that
    /// failed. Record capture clears this under the state lock before IO,
    /// so a push or a change landing during persistence remains pending.
    recovery_pending: bool,
    /// A watcher's reconcile of the session's file was not admitted to its
    /// path in time: the flusher's next tick reconciles it, as the document
    /// session's `fold_owed` says. A reconcile clears it.
    fold_owed: bool,
    /// The close told the attachments `closed`, which stops their boards:
    /// their sockets close as at the end of live editing, also at an exit.
    told_closed: bool,
    /// CAS token of the last flushed (or adopted) disk state. None
    /// when the file is gone or the token is unknown; a CAS write
    /// against None creates the file.
    flushed_mtime_ns: Option<i64>,
    /// Size paired with the flushed token when its disk stat is known.
    flushed_size: Option<u64>,
    /// Version captured by the flush in flight; a commit only clears
    /// `dirty_since` when the version still matches, so edits landing
    /// mid-flush keep the session dirty.
    flush_epoch_version: u64,
    /// Consecutive flush failures. Each one fans its error, the first
    /// included.
    flush_failures: u32,
    /// The error of the last failed flush, while failures persist; an
    /// attach's answer restates it.
    last_flush_error: Option<String>,
    /// Hashes of raw file text this session itself put on (or adopted
    /// from) disk. A reconcile read matching the ring is our own bytes
    /// under a re-stamped mtime, never an external edit.
    disk_echo: DiskEchoRing,
    /// What a move or a delete of the file holds of the session
    /// ([`MoveState`]). A move holds it from its preparation of the session
    /// to its settle: its flag, then, from the move's write, its mark, which
    /// keeps the state the move's removed mark replaced for the settle to put
    /// back where the rename failed, as a document session's `move_state`
    /// does. A delete holds it by the same flag alone, from its hold of the
    /// session ([`SceneRegistry::hold_delete`]), or, for a folder and for a
    /// file on another device, from its flags before its removal, to its
    /// settle or its drop. A push meanwhile is refused
    /// `moving`, not `removed`. Only the
    /// token that set the hold takes it back ([`Leaving`]).
    move_state: Option<MoveState>,
    /// The owner given to the last hold of the session, a move's or a
    /// delete's: each preparation gives the next
    /// ([`SceneRegistry::prepare_for_move`]), so no two tokens of one session
    /// own its hold.
    last_move_owner: u64,
    /// The bytes an overwrite's look found in the file, which its forced
    /// flush expects there in place of the baseline's, as the document
    /// session's `overwrite_over` are. Taken by the next flush.
    overwrite_over: Option<String>,
}

/// What a move or a delete of a drawing's file holds of its session
/// ([`SceneState::move_state`]): set by a move's preparation and its write,
/// or by a delete's hold of the session, and taken back by the token that
/// set it ([`Leaving`]), whose `owner` it names.
#[derive(Debug)]
enum MoveState {
    /// A move, a folder's delete or a file's on another device prepared the
    /// session
    /// ([`SceneRegistry::prepare_for_move`]), or a delete holds it
    /// ([`SceneRegistry::hold_delete`]): a push is refused `moving`, and
    /// nothing else of the session differs.
    Flagged { owner: u64 },
    /// The move wrote the session and holds it as removed
    /// ([`SceneRegistry::write_for_move`]); `left` is the state its mark
    /// replaced.
    Marked { owner: u64, left: SessionState },
}

impl MoveState {
    /// The token that set the hold.
    fn owner(&self) -> u64 {
        match self {
            Self::Flagged { owner } | Self::Marked { owner, .. } => *owner,
        }
    }
}

/// A registered attachment. Dropping it detaches: the outbox and
/// cursor are removed (peers see `cursor-gone`), and the last drop
/// stamps the detach time and requests a prompt flush.
pub struct SceneAttachHandle {
    registry: Arc<SceneRegistry>,
    session: Arc<SceneSession>,
    attach_id: u64,
    #[cfg(test)]
    origin: Option<Origin>,
    replace_retry: bool,
    client: Option<String>,
    frames: Option<mpsc::UnboundedReceiver<String>>,
    /// The generation the attach was admitted in. A push takes no admission,
    /// so its acceptance checks that the gate is open in this one: a reset or
    /// an import that began another since leaves the attachment taking no
    /// edit.
    generation: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    /// Path validation or the seeding disk read failed (missing file,
    /// not readable text, non-UTF-8, ...).
    #[error(transparent)]
    Workspace(#[from] ChanError),
    /// The file read fine but is not a usable scene (corrupt JSON or
    /// over the size cap). The client degrades to the classic path
    /// rather than letting a flush overwrite a file the session could
    /// not represent.
    #[error(transparent)]
    Scene(#[from] SceneError),
    #[error("scene session read task failed: {0}")]
    Task(String),
    /// The path gate did not admit the attach in time ([`Busy`]), or the
    /// attach met a session a move holds, by its flag or its mark, or a
    /// delete holds by its flag: the socket hears `path-busy` and dials again.
    #[error("path busy")]
    Busy,
    #[error("client id already bound")]
    ClientInUse,
    #[error("cannot verify the moved drawing")]
    MoveUnverified,
    /// A proved old-path resume has only this terminal, no registration.
    #[error("drawing moved")]
    Moved(String),
    /// The drawing's recovery record would not fit its budget.
    #[error(
        "this drawing is too large to keep a recovery copy of its unsaved changes; \
         it is edited without live editing"
    )]
    RecordTooLarge,
}

/// What a scene session is built from ([`scene_seed_read`]): the disk, or
/// the marker and token of a file present but unreadable, beside its usable
/// recovery record.
type SceneSeed = (
    Option<(String, FileStat)>,
    Option<(u64, Option<i64>)>,
    Option<RecoveryRecord>,
);

/// The session a first attach of `path` builds from what its seed read
/// ([`scene_seed_read`]): from its recovery record, or from the disk, whose
/// drawing must fit its write budget and its record the record budget.
/// Blocking.
fn build_attached(
    path: &str,
    (disk, unreadable_disk, recovery): SceneSeed,
) -> Result<SceneSession, AttachError> {
    if let Some((text, stat)) = &disk {
        let write_budget = semantic_write_budget(Some(stat.size));
        if text.len() as u64 > write_budget {
            return Err(AttachError::Scene(SceneError::TooLarge {
                bytes: text.len() as u64,
                limit: write_budget,
            }));
        }
    }
    match (recovery, disk) {
        (Some(record), disk) => SceneSession::from_recovery(path, disk, unreadable_disk, record)
            .map_err(AttachError::Task),
        (None, Some((text, stat))) => {
            let scene = Scene::parse(&text)?;
            let session = SceneSession::new(path, &text, scene, &stat);
            if !session.record_fits() {
                return Err(AttachError::RecordTooLarge);
            }
            Ok(session)
        }
        (None, None) => Err(AttachError::Workspace(ChanError::NotFound(format!(
            "not found: {path}"
        )))),
    }
}

/// What a scene session for `path` is built from, beside its usable
/// `recovery` record: the disk, or the marker of a file present but
/// unreadable. Blocking.
fn scene_seed_read(
    ws: &Workspace,
    path: &str,
    recovery: Option<RecoveryRecord>,
    repair: bool,
) -> Result<SceneSeed, ChanError> {
    // As the document seed read: beside a record, a path through a file
    // where a directory was names a gone file.
    let classified = if recovery.is_some() {
        recovery::classify_recorded_file(ws, path)?
    } else {
        ws.classify_workspace_path(path)?
    };
    let regular = matches!(classified, WorkspacePath::Regular(_));
    let (disk, unreadable_disk) = match classified {
        WorkspacePath::Missing => (None, None),
        WorkspacePath::Regular(_) | WorkspacePath::Directory(_) => {
            match drawing_disk(ws, path) {
                DrawingDisk::Read(text, stat) => (Some((text, stat)), None),
                DrawingDisk::Gone(error) | DrawingDisk::Unknown(error) => return Err(error),
                DrawingDisk::Unreadable { stat, hash, error } => {
                    // A file past the bound is a known conflict side. A failed
                    // read during repair leaves the record for another attempt.
                    if recovery.is_none()
                        || (repair
                            && regular
                            && stat.size <= chan_workspace::workspace::RECOVERY_RECORD_LIMIT
                            && matches!(
                                error,
                                ChanError::Io(_)
                                    | ChanError::NotFound(_)
                                    | ChanError::WorkspaceRootMissing(_)
                                    | ChanError::RootUnavailable { .. }
                            ))
                    {
                        return Err(error);
                    }
                    (None, Some((hash, stat.mtime_ns)))
                }
            }
        }
        WorkspacePath::Special(kind) if recovery.is_some() => {
            let marker = format!("{UNREADABLE_DISK_MARKER}:special:{kind:?}");
            (None, Some((content_hash(&marker), None)))
        }
        WorkspacePath::Special(_) => {
            return Err(ChanError::Io(
                "scene session source is not a regular file".into(),
            ));
        }
    };
    Ok((disk, unreadable_disk, recovery))
}

/// A scene record whose two scenes parse, or why this reader cannot use it.
pub(crate) fn usable_scene_record(
    path: &str,
    record: RecoveryRecord,
) -> Result<RecoveryRecord, String> {
    let validation = Scene::parse(&record.authority.content)
        .and_then(|_| Scene::parse(&record.baseline.content));
    match validation {
        Ok(_) => Ok(record),
        Err(error) => {
            tracing::warn!(path, %error, "a scene recovery record holds no drawing this reader can read");
            Err(recovery::UNREADABLE_DRAWING.to_string())
        }
    }
}

/// A push the route must answer with an `error` frame and close the
/// attachment.
#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error(transparent)]
    Scene(#[from] SceneError),
    #[error("session closed")]
    Closed,
    #[error("the drawing was replaced; reconnect to send edits")]
    Replaced,
    /// A storage reset is under way, or a reset or an import began a
    /// generation after the attach was admitted (see the document
    /// registry's).
    #[error("the workspace is being reset; the edit was not applied and is sent again later")]
    Resetting,
    /// The session is in the removed state: it takes no edit until a file is
    /// back at the path (see the document registry's).
    #[error("the file is gone; the edit was not applied, and none is until the file is back")]
    Removed,
    /// A move of the file holds the session, from the move's preparation of
    /// the session to its settle, or a delete of it does, from its hold of
    /// the session to its settle or its drop, and it takes no edit then (see
    /// the document registry's).
    #[error("the file is being moved; the edit was not applied and is sent again later")]
    Moving,
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Serialization of the scene wire frames cannot fail: every shape is
/// string-keyed plain data. The pin tests in path_gate/session/scene.rs
/// would catch a change that breaks this before it could panic here.
fn serialize(frame: &ServerFrame) -> String {
    serde_json::to_string(frame).expect("serialize scene server frame")
}

/// The fan payload for one accepted mutation. `version` is the session
/// version after the mutation committed.
fn update_frame(version: u64, applied: Applied) -> String {
    serialize(&ServerFrame::Update {
        version,
        elements: applied.elements,
        app_state: applied.app_state,
        files: (!applied.files.is_empty()).then_some(serde_json::Value::Object(applied.files)),
    })
}

fn snapshot_frame(path: &str, st: &SceneState, client: Option<String>) -> String {
    let cursors = st
        .cursors
        .iter()
        .map(|(id, c)| PeerSceneCursor {
            id: *id,
            w: c.window_id.clone(),
            x: c.x,
            y: c.y,
            tool: c.tool.clone(),
            selected: c.selected.clone(),
        })
        .collect();
    serialize(&ServerFrame::Snapshot {
        client,
        path: path.to_string(),
        version: st.version,
        elements: st.scene.elements_snapshot(),
        app_state: serde_json::Value::Object(st.scene.app_state().clone()),
        files: serde_json::Value::Object(st.scene.files().clone()),
        dirty: st.session_state.is_dirty(),
        conflicted: matches!(st.session_state, SessionState::Conflicted(_)),
        conflict_disk_mtime_ns: st
            .session_state
            .conflict_disk_mtime_ns()
            .map(|side| side.map(|ns| ns.to_string())),
        conflict_disk_side: st.session_state.conflict_disk_side(),
        mtime_ns: st.flushed_mtime_ns.map(|n| n.to_string()),
        size: st.flushed_size,
        cursors,
    })
}

fn flush_frame(st: &SceneState) -> String {
    serialize(&ServerFrame::Flush {
        dirty: st.session_state.is_dirty(),
        mtime_ns: st.flushed_mtime_ns.map(|n| n.to_string()),
        size: st.flushed_size,
        error: None,
    })
}

/// The file a drawing's reload found, read under the session's io lock.
enum ReloadDisk {
    /// The file's text and its stat.
    Read(String, FileStat),
    /// No file is at the path.
    Gone,
    /// A file it cannot read, or a disk it cannot look at.
    Unusable,
}

/// The frame that tells a drawing's pages the disk side `conflict` holds
/// now, by the file's time (none for a gone file) and the side's name: the
/// time and the name an overwrite names.
fn conflict_frame(conflict: &SessionConflict) -> String {
    serialize(&ServerFrame::Conflict {
        active: true,
        disk_mtime_ns: conflict.disk_mtime_ns.map(|n| n.to_string()),
        disk_side: conflict.disk_side(),
    })
}

impl SceneState {
    fn fence_attaches(&mut self) {
        if let Some(next) = self.replace_id.checked_add(1) {
            self.replace_id = next;
        }
        for sink in self.attaches.values_mut() {
            sink.fence = ReplaceFence::Pending;
        }
    }

    fn fan(&self, json: &str) {
        for sink in self.attaches.values() {
            // A send only fails when the pump died; its handle drop
            // cleans the attach up.
            let _ = sink.outbox.send(json.to_owned());
        }
    }

    fn fan_except(&self, skip: u64, json: &str) {
        for (id, sink) in &self.attaches {
            if *id != skip {
                let _ = sink.outbox.send(json.to_owned());
            }
        }
    }

    fn send_to(&self, id: u64, json: String) {
        if let Some(sink) = self.attaches.get(&id) {
            let _ = sink.outbox.send(json);
        }
    }

    fn mark_dirty(&mut self) {
        self.session_state.mark_dirty(self.version);
    }

    /// Whether a move holds the session, by its flag or by its mark, or a
    /// delete by its flag ([`MoveState`]).
    fn held_by_move(&self) -> bool {
        self.move_state.is_some()
    }

    /// Move the session to `state`, answering the state it left, with its
    /// record due, as a document session's change of state leaves it.
    fn set_session_state(&mut self, state: SessionState) -> SessionState {
        self.recovery_pending = true;
        std::mem::replace(&mut self.session_state, state)
    }

    /// A flush wrote every change it captured: the session is dirty no
    /// more, and its record is due, as for any change of state.
    fn clear_after_flush(&mut self) {
        self.session_state.clear_after_flush();
        self.recovery_pending = true;
    }

    /// The disk is in step again: no failure to report or restate.
    fn clear_flush_failures(&mut self) {
        self.flush_failures = 0;
        self.last_flush_error = None;
    }
}

impl SceneSession {
    fn new(path: &str, seed_text: &str, scene: Scene, stat: &FileStat) -> Self {
        #[cfg(test)]
        crate::path_gate::collab_sessions::worked_on::note(path);
        // The seed is disk-adopted content: a stale read serving those
        // raw bytes back later must count as an echo, not an external
        // edit. The ring holds raw file text, not the serialize_file
        // form, because a stale read returns exactly what was on disk.
        let mut disk_echo = DiskEchoRing::new();
        disk_echo.note_adopted(content_hash(seed_text));
        let baseline_content = scene.serialize_file();
        let baseline = DurableBaseline {
            content_hash: content_hash(&baseline_content),
            verbatim: baseline_content == seed_text,
            content: baseline_content,
            mtime_ns: stat.mtime_ns,
            authority_version: 0,
        };
        Self {
            path: path.to_string(),
            movement: None,
            state: Mutex::new(SceneState {
                #[cfg(test)]
                replace_nonce: None,
                scene,
                write_budget: semantic_write_budget(Some(stat.size)),
                version: 0,
                replace_id: 0,
                attaches: HashMap::new(),
                cursors: HashMap::new(),
                session_state: SessionState::Clean,
                baseline,
                flush_now: false,
                recovery_pending: false,
                fold_owed: false,
                told_closed: false,
                move_state: None,
                last_move_owner: 0,
                overwrite_over: None,
                flushed_mtime_ns: stat.mtime_ns,
                flushed_size: stat.mtime_ns.map(|_| stat.size),
                flush_epoch_version: 0,
                flush_failures: 0,
                last_flush_error: None,
                disk_echo,
            }),
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            record_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            fail_after_preflight: AtomicBool::new(false),
            #[cfg(test)]
            record_gate: Mutex::new(None),
            #[cfg(test)]
            write_gate: Mutex::new(None),
            #[cfg(test)]
            store_gate: Mutex::new(None),
            #[cfg(test)]
            resolve_gate: Mutex::new(None),
            #[cfg(test)]
            file_write_gate: Mutex::new(None),
        }
    }

    /// The session `record` and the disk settle on, its record due for a
    /// write or a removal at the flusher's next tick whatever state it
    /// settled in (see the document session's).
    fn from_recovery(
        path: &str,
        disk: Option<(String, FileStat)>,
        unreadable_disk: Option<(u64, Option<i64>)>,
        record: RecoveryRecord,
    ) -> Result<Self, String> {
        #[cfg(test)]
        crate::path_gate::collab_sessions::worked_on::note(path);
        let mut session = Self::settle_recovery(path, disk, unreadable_disk, record)?;
        session
            .state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .recovery_pending = true;
        Ok(session)
    }

    fn settle_recovery(
        path: &str,
        disk: Option<(String, FileStat)>,
        unreadable_disk: Option<(u64, Option<i64>)>,
        record: RecoveryRecord,
    ) -> Result<Self, String> {
        let authority = Scene::parse(&record.authority.content)
            .map_err(|error| format!("parse recovered scene authority: {error}"))?;
        let baseline_scene = Scene::parse(&record.baseline.content)
            .map_err(|error| format!("parse recovered scene baseline: {error}"))?;
        let (disk_text, disk_scene, disk_stat) = match disk {
            Some((text, stat)) => {
                let scene = Scene::parse(&text).ok();
                (text, scene, Some(stat))
            }
            None => (String::new(), None, None),
        };
        let disk_mtime_ns = disk_stat
            .as_ref()
            .and_then(|stat| stat.mtime_ns)
            .or_else(|| unreadable_disk.and_then(|(_, mtime_ns)| mtime_ns));
        let disk_present = disk_stat.is_some();
        let baseline_hash = content_hash(&record.baseline.content);
        if baseline_hash != record.baseline.content_hash {
            return Err("scene recovery baseline hash mismatch".into());
        }
        if record.baseline.authority_version > record.authority.version {
            return Err("scene recovery baseline version is ahead of authority".into());
        }
        if record.authority.content.len() as u64 > record.authority.write_budget {
            return Err("scene recovery authority exceeds its write budget".into());
        }

        let disk_canonical = disk_scene.as_ref().map(Scene::serialize_file);
        let disk_hash = if disk_present {
            content_hash(&disk_text)
        } else if let Some((version, _)) = unreadable_disk {
            version
        } else {
            content_hash(REMOVED_DISK_MARKER)
        };
        let version = record.authority.version;
        let baseline = DurableBaseline {
            content: record.baseline.content,
            content_hash: baseline_hash,
            mtime_ns: record.baseline.mtime_ns,
            authority_version: record.baseline.authority_version,
            // A restored record does not carry the raw disk bytes.
            verbatim: false,
        };
        let disk_matches_authority = disk_scene
            .as_ref()
            .is_some_and(|scene| scene.file_content_eq(&authority));
        let disk_matches_baseline = disk_scene
            .as_ref()
            .is_some_and(|scene| scene.file_content_eq(&baseline_scene));
        // An outside edit made while the server was down is merged as the
        // live session merges it (`merge_disk`): a present, valid, non-empty
        // file that is neither side, within the file's write budget. The
        // merged scene is numbered past the record, and the disk the merge
        // read is its baseline.
        if matches!(record.lifecycle, RecoveryState::Dirty)
            && !disk_matches_authority
            && !disk_matches_baseline
            && !disk_text.is_empty()
            && scene::validate_merge_input(&disk_text).is_ok()
        {
            if let (Some(stat), Some(disk_canonical)) =
                (disk_stat.as_ref(), disk_canonical.as_ref())
            {
                let disk_budget = semantic_write_budget(Some(stat.size));
                let mut merged_scene = authority.clone();
                let merged = scene::merge_three_way_with_limit(
                    &baseline.content,
                    &authority,
                    &disk_text,
                    disk_budget,
                )
                .ok()
                .filter(|merged| {
                    merged_scene
                        .apply_replace_with_limit(merged, &mut fresh_nonce, disk_budget)
                        .is_ok()
                });
                if merged.is_some() {
                    tracing::info!(
                        path = %path,
                        "scene recovery merged an outside edit made while the server was down"
                    );
                    let version = version + 1;
                    let session_state = if Scene::parse(disk_canonical)
                        .is_ok_and(|disk| disk.file_content_eq(&merged_scene))
                    {
                        SessionState::Clean
                    } else {
                        SessionState::Dirty {
                            since: Instant::now(),
                        }
                    };
                    let baseline = DurableBaseline {
                        content_hash: content_hash(disk_canonical),
                        verbatim: disk_canonical.as_str() == disk_text,
                        content: disk_canonical.clone(),
                        mtime_ns: disk_mtime_ns,
                        authority_version: version,
                    };
                    return Ok(Self::recovered(
                        path,
                        merged_scene,
                        version,
                        disk_budget,
                        session_state,
                        baseline,
                        disk_hash,
                        disk_mtime_ns,
                        Some(stat.size),
                    ));
                }
            }
        }
        let session_state = match record.lifecycle {
            RecoveryState::Clean if disk_present && disk_scene.is_some() => {
                return Ok(Self::new(
                    path,
                    &disk_text,
                    disk_scene.expect("present disk has scene"),
                    disk_stat.as_ref().expect("present disk has stat"),
                ));
            }
            RecoveryState::Clean => {
                return Err("scene recovery is clean but the source file is unusable".into());
            }
            RecoveryState::Dirty if disk_matches_authority => SessionState::Clean,
            RecoveryState::Dirty if disk_matches_baseline => SessionState::Dirty {
                since: Instant::now(),
            },
            RecoveryState::Dirty => SessionState::Conflicted(SessionConflict {
                id: format!("scene-{}", NEXT_CONFLICT_ID.fetch_add(1, Ordering::Relaxed)),
                baseline_version: baseline_hash,
                disk_version: disk_hash,
                authority_version: version,
                disk_mtime_ns,
                pending: None,
            }),
            RecoveryState::Conflicted { conflict } => {
                if conflict.baseline_version != baseline_hash
                    || conflict.authority_version != version
                {
                    return Err("scene recovery conflict version mismatch".into());
                }
                let collapsed = if disk_matches_authority {
                    Some(("clean", SessionState::Clean))
                } else if disk_matches_baseline {
                    Some((
                        "dirty",
                        SessionState::Dirty {
                            since: Instant::now(),
                        },
                    ))
                } else {
                    None
                };
                if let Some((collapsed_to, state)) = collapsed {
                    tracing::info!(
                        path = %path,
                        collapsed_to,
                        "scene recovery conflict matches live disk"
                    );
                    state
                } else {
                    SessionState::Conflicted(SessionConflict {
                        id: conflict.id,
                        baseline_version: baseline_hash,
                        disk_version: disk_hash,
                        authority_version: version,
                        disk_mtime_ns,
                        pending: None,
                    })
                }
            }
            RecoveryState::Removed if disk_present && disk_scene.is_some() => {
                return Ok(Self::new(
                    path,
                    &disk_text,
                    disk_scene.expect("present disk has scene"),
                    disk_stat.as_ref().expect("present disk has stat"),
                ));
            }
            RecoveryState::Removed => {
                return Err("scene recovery source file is still missing".into());
            }
        };
        let baseline = if matches!(session_state, SessionState::Clean) {
            DurableBaseline {
                content_hash: content_hash(
                    disk_canonical
                        .as_ref()
                        .expect("clean recovery has disk content"),
                ),
                verbatim: disk_canonical.as_deref() == Some(disk_text.as_str()),
                content: disk_canonical.expect("clean recovery has disk content"),
                mtime_ns: disk_mtime_ns,
                authority_version: version,
            }
        } else {
            baseline
        };
        Ok(Self::recovered(
            path,
            authority,
            version,
            record.authority.write_budget,
            session_state,
            baseline,
            disk_hash,
            disk_mtime_ns,
            disk_stat.as_ref().map(|stat| stat.size),
        ))
    }

    /// The object `from_recovery` settled on.
    #[allow(clippy::too_many_arguments)]
    fn recovered(
        path: &str,
        scene: Scene,
        version: u64,
        write_budget: u64,
        session_state: SessionState,
        baseline: DurableBaseline,
        disk_hash: u64,
        disk_mtime_ns: Option<i64>,
        disk_size: Option<u64>,
    ) -> Self {
        let mut disk_echo = DiskEchoRing::new();
        disk_echo.note_adopted(disk_hash);
        Self {
            path: path.to_string(),
            movement: None,
            state: Mutex::new(SceneState {
                #[cfg(test)]
                replace_nonce: None,
                scene,
                write_budget,
                version,
                replace_id: 0,
                attaches: HashMap::new(),
                cursors: HashMap::new(),
                session_state,
                baseline,
                flush_now: false,
                recovery_pending: false,
                fold_owed: false,
                told_closed: false,
                move_state: None,
                last_move_owner: 0,
                overwrite_over: None,
                flushed_mtime_ns: disk_mtime_ns,
                flushed_size: disk_mtime_ns.and(disk_size),
                flush_epoch_version: version,
                flush_failures: 0,
                last_flush_error: None,
                disk_echo,
            }),
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            record_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            fail_after_preflight: AtomicBool::new(false),
            #[cfg(test)]
            record_gate: Mutex::new(None),
            #[cfg(test)]
            write_gate: Mutex::new(None),
            #[cfg(test)]
            store_gate: Mutex::new(None),
            #[cfg(test)]
            resolve_gate: Mutex::new(None),
            #[cfg(test)]
            file_write_gate: Mutex::new(None),
        }
    }

    /// The record this session's state calls for: `None` when the state is
    /// clean or removed. Clears `recovery_pending`; the caller writes or
    /// removes under `record_lock`.
    fn record_capture(&self) -> Option<RecoveryRecord> {
        let mut st = self.lock_state();
        st.recovery_pending = false;
        self.record_for(&st)
    }

    fn record_for(&self, st: &SceneState) -> Option<RecoveryRecord> {
        let lifecycle = match &st.session_state {
            SessionState::Clean | SessionState::Removed => return None,
            SessionState::Dirty { .. } => RecoveryState::Dirty,
            SessionState::Observing { dirty_since, .. } => {
                if dirty_since.is_some() {
                    RecoveryState::Dirty
                } else {
                    return None;
                }
            }
            SessionState::Conflicted(conflict) => RecoveryState::Conflicted {
                conflict: RecoveryConflict {
                    id: conflict.id.clone(),
                    baseline_version: conflict.baseline_version,
                    disk_version: conflict.disk_version,
                    authority_version: conflict.authority_version,
                    disk_mtime_ns: conflict.disk_mtime_ns,
                },
            },
        };
        Some(Self::record_of(&self.path, st, lifecycle))
    }

    fn record_of(path: &str, st: &SceneState, lifecycle: RecoveryState) -> RecoveryRecord {
        RecoveryRecord::new(
            RecoveryKind::Scene,
            path.to_string(),
            RecoveryAuthority {
                content: st.scene.serialize_file(),
                version: st.version,
                write_budget: st.write_budget,
                flushed_mtime_ns: st.flushed_mtime_ns,
            },
            RecoveryBaseline {
                content: st.baseline.content.clone(),
                content_hash: st.baseline.content_hash,
                mtime_ns: st.baseline.mtime_ns,
                authority_version: st.baseline.authority_version,
            },
            lifecycle,
        )
    }

    /// Whether this session's record, with the scene in both copies, fits
    /// the record budget. Sized without writing.
    fn record_fits(&self) -> bool {
        let st = self.lock_state();
        recovery::fits(&Self::record_of(&self.path, &st, RecoveryState::Dirty))
    }

    /// [`Self::persist_record_under`] under no lease, for a test that drives
    /// the session outside its registry's gate.
    #[cfg(test)]
    async fn persist_record(self: &Arc<Self>, workspace: &Arc<Workspace>) -> Result<(), String> {
        self.persist_record_under(workspace, None).await
    }

    /// Write or remove this session's record for its state now, under
    /// `record_lock` from the capture through the IO. The only place a
    /// session's record is written or removed. A write or removal that fails
    /// leaves `recovery_pending` set: the record does not hold the state, and
    /// the flusher's next tick tries again.
    ///
    /// A closed session writes nothing, as a document session's does: its
    /// close set `closed` under this lock after its own last record write.
    /// The lock's guard is the blocking job's until its IO lands, as a
    /// document session's is, so a dropped caller lets no close or reap past.
    ///
    /// The write runs under `cover`, a lease its caller holds that covers the
    /// session's path: it goes with the lock's guard into the blocking job
    /// and drops after the guard when the job returns, so a dropped caller
    /// lets the path go only once the IO has landed. None only for a test's
    /// write outside its registry's gate ([`Self::persist_record`]).
    async fn persist_record_under(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        cover: Option<Lease>,
    ) -> Result<(), String> {
        let record_lock = Arc::clone(&self.record_lock).lock_owned().await;
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let record = self.record_capture();
        #[cfg(test)]
        self.wait_at_record_gate().await;
        let workspace = Arc::clone(workspace);
        let session = Arc::clone(self);
        #[cfg(test)]
        let store_gate = self
            .store_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        tokio::task::spawn_blocking(move || {
            // The guard drops first, then the share of the lease.
            let _record = (record_lock, cover);
            #[cfg(test)]
            if let Some(gate) = &store_gate {
                gate.hold();
            }
            let stored = match record {
                Some(record) => recovery::store(&workspace, &record),
                None => recovery::remove(&workspace, RecoveryKind::Scene, &session.path),
            };
            #[cfg(test)]
            if let Some(gate) = &store_gate {
                gate.landed();
            }
            if stored.is_err() {
                session.lock_state().recovery_pending = true;
            }
            stored.map_err(|error| error.to_string())
        })
        .await
        .unwrap_or_else(|error| {
            self.lock_state().recovery_pending = true;
            Err(format!("scene recovery write task failed: {error}"))
        })
    }

    #[cfg(test)]
    async fn wait_at_record_gate(&self) {
        let gate = self
            .record_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// Hold this session's next record write or removal at its gate, after
    /// its capture, as a document session's.
    #[cfg(test)]
    pub(crate) fn test_hold_next_record(&self, gate: crate::path_gate::doc_sessions::RecordGate) {
        *self
            .record_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Hold the IO of this session's next record write or removal inside its
    /// blocking job, as a document session's.
    #[cfg(test)]
    pub(crate) fn test_hold_next_store(&self, gate: crate::path_gate::doc_sessions::StoreGate) {
        *self
            .store_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Hold this session's next write of its file inside the blocking job
    /// that does it, as a document session's.
    #[cfg(test)]
    pub(crate) fn test_hold_in_next_write(&self, gate: crate::path_gate::doc_sessions::StoreGate) {
        *self
            .file_write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// The session's `io_lock`, for a test outside this module that waits
    /// for it.
    #[cfg(test)]
    pub(crate) fn test_io_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.io_lock
    }

    /// Mark this session's record as not holding its state, as a record
    /// write or removal that failed leaves it.
    #[cfg(test)]
    pub(crate) fn test_mark_record_pending(&self) {
        self.lock_state().recovery_pending = true;
    }

    /// Hold this session's next reload that resolves between its change of
    /// the session and its record step.
    #[cfg(test)]
    pub(crate) fn test_hold_after_resolve(&self, gate: crate::path_gate::doc_sessions::RecordGate) {
        *self
            .resolve_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_resolve_gate(&self) {
        let gate = self
            .resolve_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// Hold this session's next write of its file at its gate, after the
    /// capture that decides it and before the write, as a document
    /// session's.
    #[cfg(test)]
    pub(crate) fn test_hold_next_write(&self, gate: crate::path_gate::doc_sessions::RecordGate) {
        *self
            .write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_write_gate(&self) {
        let gate = self
            .write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// The flusher tick's record write, under `record_lock` alone, and under
    /// `cover`, a lease that covers the session's path, to its end: the
    /// write's job holds it to the end of its IO.
    async fn persist_pending_recovery_under(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        cover: Lease,
    ) {
        if !self.lock_state().recovery_pending {
            return;
        }
        if let Err(error) = self.persist_record_under(workspace, Some(cover)).await {
            tracing::warn!(
                path = self.path,
                %error,
                "scene recovery persistence degraded"
            );
        }
    }

    /// [`Self::persist_pending_recovery_under`] for a test that drives the
    /// session outside its registry's gate.
    #[cfg(test)]
    async fn persist_pending_recovery(self: &Arc<Self>, workspace: &Arc<Workspace>) {
        let cover = crate::path_gate::doc_sessions::test_cover(&self.path).await;
        self.persist_pending_recovery_under(workspace, cover).await;
    }

    #[cfg(test)]
    pub(crate) async fn persist_recovery(self: &Arc<Self>, workspace: &Arc<Workspace>) {
        let _io = self.io_lock.lock().await;
        if let Err(error) = self.persist_record(workspace).await {
            tracing::warn!(
                path = self.path,
                %error,
                "scene recovery persistence degraded"
            );
        }
    }

    /// Take this session's io lock under `cover`, a lease that covers the
    /// session's path, for as long as the caller, or a blocking job it hands
    /// the guard to, keeps the guard: the lease goes with it.
    async fn lock_io(&self, cover: Lease) -> IoGuard {
        debug_assert!(
            cover.holds(&self.path),
            "the io lock's lease covers its path"
        );
        Covered::new(Arc::clone(&self.io_lock).lock_owned().await, cover)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SceneState> {
        // Session state remains memory-safe after a panicking writer; recover
        // so cleanup and later requests continue from the state it left.
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    // Test-surface accessor; production code reads the atomic directly.
    #[cfg(test)]
    pub fn attach_count(&self) -> usize {
        self.attach_count.load(Ordering::Relaxed)
    }

    /// Whether the session is dirty and whether a prompt flush is pending.
    #[cfg(test)]
    pub(in crate::path_gate) fn test_flush_state(&self) -> (bool, bool) {
        let st = self.lock_state();
        (st.session_state.is_dirty(), st.flush_now)
    }

    /// Swap the echo ring for one with a short TTL so tests can
    /// observe expiry without waiting through the production window.
    /// Discards existing entries; call before the writes under test.
    #[cfg(test)]
    fn test_set_disk_echo_ttl(&self, ttl: Duration) {
        self.lock_state().disk_echo = DiskEchoRing::with_ttls(ttl, ttl);
    }

    #[cfg(test)]
    fn test_age_disk_echo(&self, age: Duration) {
        self.lock_state().disk_echo.test_age_by(age);
    }

    /// Age the pending absence past CORROBORATE_AFTER so the next
    /// reconcile confirms the removal; for route-level tests that
    /// exercise the removed flow without sleeping.
    #[cfg(test)]
    pub(crate) fn test_backdate_pending_removal(&self) {
        let mut st = self.lock_state();
        let pending = st
            .session_state
            .removal_observation_mut()
            .expect("a pending removal to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    #[cfg(test)]
    pub(crate) fn test_force_conflict(&self, disk_text: String, stat: &FileStat) {
        self.apply_merge_outcome(disk_text, stat, MergeOutcome::Conflict);
    }

    #[cfg(test)]
    pub(crate) fn test_fail_after_preflight(&self) {
        self.fail_after_preflight.store(true, Ordering::Relaxed);
    }

    /// Current authority scene in its file form plus the session CAS
    /// token, for the GET divert: a client reads exactly what a flush
    /// would write, under a token consistent with the session.
    #[cfg(test)]
    pub fn authority_view(&self) -> (String, Option<i64>) {
        let st = self.lock_state();
        (st.scene.serialize_file(), st.flushed_mtime_ns)
    }

    /// Atomic GET view: authority bytes and every piece of metadata
    /// the client must retain for a subsequent CAS write.
    pub(crate) fn http_read_view(&self) -> HttpReadView {
        let st = self.lock_state();
        HttpReadView {
            content: st.scene.serialize_file(),
            disk_mtime_ns: st.flushed_mtime_ns,
            authority_version: st.version,
            epoch: None,
            disk_conflicted: st.session_state.conflict_disk_mtime_ns().is_some(),
            conflict_mtime_ns: st.session_state.conflict_disk_mtime_ns(),
            conflict_disk_side: st.session_state.conflict_disk_side(),
        }
    }

    /// Atomic PUT preflight view: session token and an outer conflict
    /// marker carrying the retained disk token.
    pub(crate) fn http_write_view(&self) -> HttpWriteView {
        let st = self.lock_state();
        HttpWriteView {
            disk_mtime_ns: st.flushed_mtime_ns,
            authority_version: st.version,
            epoch: None,
            conflict_mtime_ns: st.session_state.conflict_disk_mtime_ns(),
            conflict_disk_side: st.session_state.conflict_disk_side(),
            write_budget: st.write_budget,
        }
    }

    /// Whether a PUT must stay on the session path. Only an explicitly
    /// removed session falls through so the classic path can recreate
    /// the file; a conflict remains session-owned even when the
    /// conflicting disk token is absent.
    pub(crate) fn diverts_http_write(&self) -> bool {
        !matches!(&self.lock_state().session_state, SessionState::Removed)
    }

    /// Session CAS token for the PUT divert's conflict check.
    #[cfg(test)]
    pub fn token(&self) -> Option<i64> {
        self.lock_state().flushed_mtime_ns
    }

    /// The session's durable side, as a test outside this module reads it:
    /// its baseline's text, its file token and size, and whether it holds
    /// a scene its file lacks.
    #[cfg(test)]
    pub(crate) fn test_durable(&self) -> (String, Option<i64>, Option<u64>, bool) {
        let st = self.lock_state();
        (
            st.baseline.content.clone(),
            st.flushed_mtime_ns,
            st.flushed_size,
            st.session_state.is_dirty(),
        )
    }

    /// Replace the whole authority scene from a file body (the `$http`
    /// divert). Changed elements fan to every attachment with bumped
    /// versions and the session turns dirty; equal content is a no-op.
    /// The caller decides when to flush.
    #[cfg(test)]
    pub fn apply_replace(&self, body: &str) -> Result<(), SceneError> {
        let mut st = self.lock_state();
        self.apply_replace_locked(&mut st, body)?;
        Ok(())
    }

    /// Apply an HTTP replacement only while automatic persistence is
    /// permitted. Collaborative updates remain live during conflicts;
    /// PUT must instead direct the caller to explicit resolution
    /// without mutating authority. While the registry's `editors` are
    /// frozen nothing is applied, as for a document, and a session that
    /// turned removed takes nothing either: the write goes to the disk path.
    ///
    /// The body is parsed before the session's state lock is taken, since
    /// the parse grows with the drawing and the lock serves every frame of
    /// the session; its outcome is answered where it was before, after the
    /// session's state. Blocking: the caller runs it on the pool.
    pub(crate) fn apply_http_replace(
        &self,
        body: &str,
        preconditions: WritePreconditions,
        editors: &Freezes,
    ) -> Result<HttpReplaceOutcome, SceneError> {
        let incoming = Scene::parse(body);
        #[cfg(test)]
        crate::path_gate::collab_sessions::worked_on::note(&self.path);
        let mut st = self.lock_state();
        // Frozen first, as a document session's: a write met by a close
        // that holds the editors is refused, not judged again.
        if editors.held() {
            return Ok(HttpReplaceOutcome::Frozen);
        }
        // A close took this session: it takes and writes nothing.
        if self.closed.load(Ordering::SeqCst) {
            return Ok(HttpReplaceOutcome::Closed);
        }
        if matches!(st.session_state, SessionState::Removed) {
            return Ok(HttpReplaceOutcome::Removed);
        }
        if let SessionState::Conflicted(conflict) = &st.session_state {
            return Ok(HttpReplaceOutcome::Conflicted {
                disk_mtime_ns: conflict.disk_mtime_ns,
                disk_side: conflict.disk_side(),
            });
        }
        let incoming = incoming?;
        let content_equal = incoming.file_content_eq(&st.scene);
        match check_write_preconditions(
            st.flushed_mtime_ns,
            Some(LiveAuthority {
                version: st.version,
                epoch: None,
            }),
            content_equal,
            &preconditions,
        ) {
            Ok(()) => {}
            Err(WritePreconditionError::Required) => {
                return Ok(HttpReplaceOutcome::PreconditionRequired {
                    current_version: st.version,
                    disk_mtime_ns: st.flushed_mtime_ns,
                });
            }
            Err(WritePreconditionError::Conflict) => {
                return Ok(HttpReplaceOutcome::Stale {
                    current_version: st.version,
                    disk_mtime_ns: st.flushed_mtime_ns,
                });
            }
        }
        self.apply_parsed_locked(&mut st, incoming)?;
        // The replacement is already authoritative even if its flush fails.
        st.fence_attaches();
        Ok(HttpReplaceOutcome::Applied {
            version: st.version,
        })
    }

    /// Take a replacing upload's body as the scene, under the upload's
    /// lease on the path ([`Self::take_judged`]). `judged` is the stat of the
    /// file the upload judged before its body arrived, as a look through
    /// that judgment found it under the lease: none where the folder the
    /// body was staged in is no longer the one the path names, or the path
    /// no longer names the judged file, unwritten. No precondition of a
    /// classic write is used: the upload names no version, and the judged
    /// file stands in for a token. Blocking: the caller runs it on the pool.
    pub(crate) fn apply_upload(
        &self,
        body: &str,
        judged: Option<&FileStat>,
        editors: &Freezes,
    ) -> Result<HttpReplaceOutcome, SceneError> {
        self.take_judged(body, Scene::parse(body), judged, None, false, editors)
    }

    /// Take a hosted MCP write's body as the scene, under the write's
    /// admission of the path ([`Self::take_judged`]), as an upload's body is
    /// taken. `looked` is the stat a look at the path found under that
    /// admission, none where it found no regular file, and `mtime_ns` the
    /// file time the write names, where it names one: a time other than the
    /// session's token is [`HttpReplaceOutcome::Stale`], as a looked file
    /// that is not the one the session last wrote or read is. `create_only`
    /// is set where the write found the path empty, so the file this
    /// session holds was made since: once the session's state and the
    /// body's parse let it through, such a write is
    /// [`HttpReplaceOutcome::FileAtPath`], whatever scene the body holds. No
    /// precondition of a classic write is used: a hosted read serves a
    /// drawing no version and no token, so a changed scene could never meet
    /// one. `incoming` is the body's parse, which the caller makes before
    /// its issue point. Blocking: the caller runs it on the pool.
    pub(crate) fn apply_hosted(
        &self,
        body: &str,
        incoming: Result<Scene, SceneError>,
        mtime_ns: Option<i64>,
        create_only: bool,
        looked: Option<&FileStat>,
        editors: &Freezes,
    ) -> Result<HttpReplaceOutcome, SceneError> {
        self.take_judged(body, incoming, looked, mtime_ns, create_only, editors)
    }

    /// Take `body` as the scene once the file `judged` and the time
    /// `claimed`, where given, show the session's file is still the one it
    /// last wrote or read, and never where the take may only create the
    /// file (`create_only`). Its callers run it under a lease on the path.
    ///
    /// In order: `incoming`, the body's parse, is made before the state lock
    /// is taken, as [`Self::apply_http_replace`] parses one; under it, frozen
    /// editors, a close, the removed state and a conflict each refuse as they
    /// refuse a whole-scene write; then a body that is no scene; then a take
    /// that may only create the file is [`HttpReplaceOutcome::FileAtPath`],
    /// naming the session's token: a session holds the path, so there is
    /// nothing left to create, and this comes before any body is taken, one
    /// equal to the scene included; then a judged file that is not the one
    /// the session last wrote or read, its time and size those of the
    /// session's token, or a claimed time other than that token, is
    /// [`HttpReplaceOutcome::Stale`], and so is any file where the session
    /// holds no token. A session that holds nothing its file lacks takes the
    /// body as a whole-scene write takes it. A dirty session merges the body
    /// three ways from its durable baseline, the body as the other side, by
    /// the rule a fold of the file into it follows, within its write budget,
    /// and a body the merge cannot take or a merge that conflicts takes
    /// nothing and is `Stale`, so edits the session holds are never replaced
    /// unseen; one that holds the body's scene already has nothing to merge.
    /// The body never reaches the file here, so the merge moves the scene
    /// alone: the baseline, the token and size, the budget and the echo ring
    /// stay the file's, the session stays dirty, and its own flush makes the
    /// merge durable. Every attachment is then fenced, as after any
    /// whole-scene write, and the answer names the version the session holds.
    fn take_judged(
        &self,
        body: &str,
        incoming: Result<Scene, SceneError>,
        judged: Option<&FileStat>,
        claimed: Option<i64>,
        create_only: bool,
        editors: &Freezes,
    ) -> Result<HttpReplaceOutcome, SceneError> {
        let mut st = self.lock_state();
        if editors.held() {
            return Ok(HttpReplaceOutcome::Frozen);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Ok(HttpReplaceOutcome::Closed);
        }
        if matches!(st.session_state, SessionState::Removed) {
            return Ok(HttpReplaceOutcome::Removed);
        }
        if let SessionState::Conflicted(conflict) = &st.session_state {
            return Ok(HttpReplaceOutcome::Conflicted {
                disk_mtime_ns: conflict.disk_mtime_ns,
                disk_side: conflict.disk_side(),
            });
        }
        let incoming = incoming?;
        if create_only {
            return Ok(HttpReplaceOutcome::FileAtPath {
                current_version: st.version,
                disk_mtime_ns: st.flushed_mtime_ns,
            });
        }
        let stale = |st: &SceneState| HttpReplaceOutcome::Stale {
            current_version: st.version,
            disk_mtime_ns: st.flushed_mtime_ns,
        };
        let written = judged.is_some_and(|stat| {
            st.flushed_mtime_ns.is_some()
                && stat.mtime_ns == st.flushed_mtime_ns
                && st.flushed_size == Some(stat.size)
        });
        let claim_holds = claimed.is_none_or(|mtime_ns| st.flushed_mtime_ns == Some(mtime_ns));
        if !written || !claim_holds {
            return Ok(stale(&st));
        }
        if !st.session_state.is_dirty() {
            self.apply_parsed_locked(&mut st, incoming)?;
        } else if !incoming.file_content_eq(&st.scene) {
            if scene::validate_merge_input(body).is_err() {
                return Ok(stale(&st));
            }
            let Ok(merged) = scene::merge_three_way_with_limit(
                &st.baseline.content,
                &st.scene,
                body,
                st.write_budget,
            ) else {
                return Ok(stale(&st));
            };
            self.apply_parsed_locked(&mut st, Scene::parse(&merged)?)?;
        }
        st.fence_attaches();
        Ok(HttpReplaceOutcome::Applied {
            version: st.version,
        })
    }

    #[cfg(test)]
    fn apply_replace_locked(&self, st: &mut SceneState, body: &str) -> Result<(), SceneError> {
        self.apply_parsed_locked(st, Scene::parse(body)?)
    }

    /// Pin this session's replacement clock ties in route tests.
    #[cfg(test)]
    pub(crate) fn set_replace_nonce_for_test(&self, nonce: u64) {
        self.lock_state().replace_nonce = Some(nonce);
    }

    #[cfg(test)]
    pub(crate) fn set_replace_id_for_test(&self, id: u64) {
        self.lock_state().replace_id = id;
    }

    fn apply_parsed_locked(&self, st: &mut SceneState, incoming: Scene) -> Result<(), SceneError> {
        #[cfg(test)]
        let mut fresh_nonce = || st.replace_nonce.unwrap_or_else(fresh_nonce);
        let applied = st.scene.apply_parsed_replace_with_limit(
            incoming,
            &mut fresh_nonce,
            st.write_budget,
        )?;
        if !applied.is_empty() {
            st.version += 1;
            let frame = update_frame(st.version, applied);
            st.fan(&frame);
            st.mark_dirty();
            // No record holds this scene until the write that follows
            // records it: a close in between keeps the session.
            st.recovery_pending = true;
        }
        Ok(())
    }

    /// Apply a result supplied by the identity-aware merge gate.
    #[cfg(test)]
    fn apply_merge_outcome(&self, disk_text: String, stat: &FileStat, outcome: MergeOutcome) {
        let mut st = self.lock_state();
        self.apply_merge_outcome_locked(&mut st, disk_text, stat, outcome);
    }

    fn apply_merge_outcome_locked(
        &self,
        st: &mut SceneState,
        disk_text: String,
        stat: &FileStat,
        outcome: MergeOutcome,
    ) {
        let disk_hash = content_hash(&disk_text);
        let disk_budget = semantic_write_budget(Some(stat.size));
        match outcome {
            MergeOutcome::Merged(merged_text) => {
                let disk_baseline = match Scene::parse(&disk_text) {
                    Ok(scene) => scene.serialize_file(),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            path = %self.path,
                            "scene merge outcome carried unusable disk content"
                        );
                        return;
                    }
                };
                let dirty_since = st.session_state.dirty_since().unwrap_or_else(Instant::now);
                let applied = match st.scene.apply_replace_with_limit(
                    &merged_text,
                    &mut fresh_nonce,
                    disk_budget,
                ) {
                    Ok(applied) => applied,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            path = %self.path,
                            "scene merge outcome was unusable"
                        );
                        return;
                    }
                };
                st.disk_echo.note_adopted(disk_hash);
                st.flushed_mtime_ns = stat.mtime_ns;
                st.flushed_size = stat.mtime_ns.map(|_| stat.size);
                if !applied.is_empty() {
                    st.version += 1;
                    let frame = update_frame(st.version, applied);
                    st.fan(&frame);
                }
                let baseline_hash = content_hash(&disk_baseline);
                st.baseline = DurableBaseline {
                    verbatim: disk_baseline == disk_text,
                    content: disk_baseline,
                    content_hash: baseline_hash,
                    mtime_ns: stat.mtime_ns,
                    authority_version: st.version,
                };
                st.write_budget = disk_budget;
                let merged = if Scene::parse(&st.baseline.content)
                    .is_ok_and(|baseline| baseline.file_content_eq(&st.scene))
                {
                    SessionState::Clean
                } else {
                    SessionState::Dirty { since: dirty_since }
                };
                st.set_session_state(merged);
                st.flush_now = st.session_state.is_dirty();
                st.clear_flush_failures();
            }
            MergeOutcome::Conflict => {
                Self::enter_conflict_locked(st, disk_hash, stat.mtime_ns);
            }
        }
    }

    /// Hold a conflict over the disk side whose hash is `disk_version` and
    /// whose file time is `disk_mtime_ns`. A session that
    /// already held a conflict tells every page the side it holds now when
    /// that side changes, its bytes or its time: an overwrite names the time
    /// its page was told. A conflict's start is told by the snapshot's
    /// `conflicted`, not here.
    fn enter_conflict_locked(st: &mut SceneState, disk_version: u64, disk_mtime_ns: Option<i64>) {
        let baseline_version = st.baseline.content_hash;
        let (id, tells_pages) = match &st.session_state {
            SessionState::Conflicted(conflict)
                if conflict.baseline_version == baseline_version
                    && conflict.disk_version == disk_version =>
            {
                (conflict.id.clone(), conflict.disk_mtime_ns != disk_mtime_ns)
            }
            held => (
                format!("scene-{}", NEXT_CONFLICT_ID.fetch_add(1, Ordering::Relaxed)),
                matches!(held, SessionState::Conflicted(_)),
            ),
        };
        let conflict = SessionConflict {
            id,
            baseline_version,
            disk_version,
            authority_version: st.version,
            disk_mtime_ns,
            pending: None,
        };
        let frame = tells_pages.then(|| conflict_frame(&conflict));
        st.set_session_state(SessionState::Conflicted(conflict));
        st.flush_now = false;
        if let Some(frame) = frame {
            st.fan(&frame);
        }
    }

    /// Fold external disk content into the session. Divergence runs
    /// the identity- and field-aware three-way merge from the durable
    /// baseline; invalid or ambiguous scene input becomes a conflict.
    fn merge_disk(&self, disk_text: String, stat: &FileStat) {
        let mut st = self.lock_state();
        if scene::validate_merge_input(&disk_text).is_err() {
            self.apply_merge_outcome_locked(&mut st, disk_text, stat, MergeOutcome::Conflict);
            return;
        }
        let disk_scene = Scene::parse(&disk_text).expect("validated scene parses");
        let disk_matches_authority = disk_scene.file_content_eq(&st.scene);
        if st.session_state.is_dirty() && !disk_matches_authority {
            let disk_budget = semantic_write_budget(Some(stat.size));
            let outcome = scene::merge_three_way_with_limit(
                &st.baseline.content,
                &st.scene,
                &disk_text,
                disk_budget,
            )
            .map(MergeOutcome::Merged)
            .unwrap_or(MergeOutcome::Conflict);
            self.apply_merge_outcome_locked(&mut st, disk_text, stat, outcome);
            return;
        }
        // Adopted disk bytes join the echo ring either way: even when
        // the parse gate below rejects them, a stale read serving the
        // same bytes again is not a fresh observation.
        let disk_hash = content_hash(&disk_text);
        let disk_budget = semantic_write_budget(Some(stat.size));
        st.disk_echo.note_adopted(disk_hash);
        match st
            .scene
            .apply_replace_with_limit(&disk_text, &mut fresh_nonce, disk_budget)
        {
            Ok(applied) => {
                if !applied.is_empty() {
                    st.version += 1;
                    let frame = update_frame(st.version, applied);
                    st.fan(&frame);
                }
                st.flushed_mtime_ns = stat.mtime_ns;
                st.flushed_size = stat.mtime_ns.map(|_| stat.size);
                let baseline_content = disk_scene.serialize_file();
                st.baseline = DurableBaseline {
                    content_hash: content_hash(&baseline_content),
                    verbatim: baseline_content == disk_text,
                    content: baseline_content,
                    mtime_ns: stat.mtime_ns,
                    authority_version: st.version,
                };
                st.write_budget = disk_budget;
                st.set_session_state(SessionState::Clean);
                st.clear_flush_failures();
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %self.path,
                    "scene session reconcile skipped unusable disk content; keeping the authority scene"
                );
            }
        }
    }

    /// The file vanished from disk. Forget the token, stop the flush
    /// clock (a deliberate delete is never resurrected: the session takes
    /// no push until a file is back at the path, which folds it back in),
    /// and tell every client.
    fn mark_removed(&self) {
        let mut st = self.lock_state();
        if st.session_state.is_dirty() {
            Self::enter_conflict_locked(&mut st, content_hash(REMOVED_DISK_MARKER), None);
            return;
        }
        Self::removed_locked(&mut st);
    }

    /// The removal of a session that holds no scene its file lacks: what
    /// [`Self::mark_removed`] does to a clean session, and a move to each
    /// session whose file it took away.
    fn removed_locked(st: &mut SceneState) {
        st.flushed_mtime_ns = None;
        st.flushed_size = None;
        st.write_budget = TEXT_WRITE_LIMIT;
        st.set_session_state(SessionState::Removed);
        st.flush_now = false;
        // Nothing to write is left, so no write is failing.
        st.clear_flush_failures();
        st.fan(&serialize(&ServerFrame::Removed));
    }

    /// Resolve a conflict in favor of the file as it is now, read under
    /// `io_lock` as a document session's reload reads it, never the disk
    /// side the conflict last took in. A valid scene is adopted through
    /// replace semantics, at the file's time and size; a gone file leaves the
    /// session removed, its pages told `removed`. A file it cannot read or
    /// that holds no drawing, or a disk it cannot look at, leaves the
    /// conflict intact and fails.
    ///
    /// A reload that resolves records the state it leaves before it lets go
    /// of `io_lock`, which the reaper must take, as a document session's
    /// reload does. As a document session's, it takes the disk side only
    /// while the session is at the version the person chose over (`chosen`;
    /// a drawing session names no object), and is otherwise
    /// [`Resolution::Stale`] with nothing taken.
    ///
    /// The reload runs under `cover`, a lease that covers the session's path,
    /// which its io lock is taken under.
    pub(in crate::path_gate) async fn reload_conflict_under(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        editors: &Freezes,
        chosen: &ChosenOver,
        cover: Lease,
    ) -> Resolution {
        let io = self.lock_io(cover).await;
        let ws = Arc::clone(workspace);
        let path = self.path.clone();
        let disk = tokio::task::spawn_blocking(move || match drawing_disk(&ws, &path) {
            DrawingDisk::Read(text, stat) => ReloadDisk::Read(text, stat),
            DrawingDisk::Gone(_) => ReloadDisk::Gone,
            DrawingDisk::Unknown(_) | DrawingDisk::Unreadable { .. } => ReloadDisk::Unusable,
        })
        .await
        .unwrap_or(ReloadDisk::Unusable);
        let resolution = self.reload_conflict_locked(editors, chosen, disk);
        if resolution == Resolution::Resolved {
            #[cfg(test)]
            self.wait_at_resolve_gate().await;
            if let Err(error) = self.persist_record_under(workspace, Some(io.cover())).await {
                tracing::warn!(error = %error, path = %self.path, "persist scene recovery failed");
            }
        }
        resolution
    }

    /// [`Self::reload_conflict_under`] for a test that drives the session
    /// outside its registry's gate.
    #[cfg(test)]
    pub(crate) async fn reload_conflict(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        editors: &Freezes,
        chosen: &ChosenOver,
    ) -> Resolution {
        let cover = crate::path_gate::doc_sessions::test_cover(&self.path).await;
        self.reload_conflict_under(workspace, editors, chosen, cover)
            .await
    }

    /// [`Self::reload_conflict`] with `io_lock` held by the caller, which
    /// read the file into `disk`.
    fn reload_conflict_locked(
        &self,
        editors: &Freezes,
        chosen: &ChosenOver,
        disk: ReloadDisk,
    ) -> Resolution {
        let mut st = self.lock_state();
        if editors.held() {
            return Resolution::Frozen;
        }
        // A close took this session: it takes and writes nothing.
        if self.closed.load(Ordering::SeqCst) {
            return Resolution::Closed;
        }
        if chosen.passed_by(st.version, None) {
            return Resolution::Stale;
        }
        if !matches!(st.session_state, SessionState::Conflicted(_)) {
            return Resolution::Failed;
        }
        let (disk_content, disk_stat) = match disk {
            ReloadDisk::Read(text, stat) => (text, stat),
            ReloadDisk::Gone => {
                Self::removed_locked(&mut st);
                return Resolution::Resolved;
            }
            ReloadDisk::Unusable => return Resolution::Failed,
        };
        let disk_hash = content_hash(&disk_content);
        let disk_budget = semantic_write_budget(Some(disk_stat.size));
        let disk_scene = match Scene::parse(&disk_content) {
            Ok(scene) => scene,
            Err(_) => return Resolution::Failed,
        };
        let applied =
            match st
                .scene
                .apply_replace_with_limit(&disk_content, &mut fresh_nonce, disk_budget)
            {
                Ok(applied) => applied,
                Err(_) => return Resolution::Failed,
            };
        let changed = !applied.is_empty();
        if changed {
            st.version += 1;
            let frame = update_frame(st.version, applied);
            st.fan(&frame);
        }
        st.disk_echo.note_adopted(disk_hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        let baseline_content = disk_scene.serialize_file();
        st.baseline = DurableBaseline {
            content_hash: content_hash(&baseline_content),
            verbatim: baseline_content == disk_content,
            content: baseline_content,
            mtime_ns: disk_stat.mtime_ns,
            authority_version: st.version,
        };
        st.write_budget = disk_budget;
        st.set_session_state(SessionState::Clean);
        st.flush_now = false;
        st.clear_flush_failures();
        // A page reads an update as a scene the file lacks, so the update
        // alone would leave every page, the one that asked included,
        // waiting for a write that never comes; the flush frame says the
        // file holds the scene and names its time and size, as a document's
        // reload does. A reload that changed nothing sends the whole state.
        let frame = if changed {
            flush_frame(&st)
        } else {
            snapshot_frame(&self.path, &st, None)
        };
        st.fan(&frame);
        Resolution::Resolved
    }

    /// Resolve a conflict in favor of the live authority. The
    /// retained disk token becomes the CAS expectation, the existing
    /// flush path writes safely, and a successful commit re-broadcasts
    /// the current authority.
    ///
    /// A write that fails resolves nothing: the session is conflicted again
    /// over the disk side it held, and its record says so, unless the
    /// failed write met a newer conflict or the file's removal, which the
    /// session then holds instead. While `editors` is frozen the session
    /// takes nothing, and so it does where it is no longer at the version
    /// the person chose over, or, where the request names the disk side it
    /// was shown, its file is not that one any more (`chosen`,
    /// [`Resolution::Stale`]).
    ///
    /// The overwrite runs under `cover`, a lease that covers the session's
    /// path, which goes with the io lock into its flush.
    pub(in crate::path_gate) async fn overwrite_conflict_under(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        editors: &Freezes,
        chosen: &ChosenOver,
        cover: Lease,
    ) -> Resolution {
        let io = self.lock_io(cover).await;
        // Under the io lock, which every reconcile takes, so the conflict
        // takes no other disk side between the look and the write.
        let found = look_at_disk(workspace, &self.path, content_hash).await;
        let (conflict, flushed_mtime_ns, flushed_size, verbatim) = {
            let mut st = self.lock_state();
            if editors.held() {
                return Resolution::Frozen;
            }
            // A close took this session: it takes and writes nothing.
            if self.closed.load(Ordering::SeqCst) {
                return Resolution::Closed;
            }
            let held = match &st.session_state {
                SessionState::Conflicted(conflict) => Some(conflict),
                _ => None,
            };
            if chosen.passed_by(st.version, None) || !chosen.finds(found.as_ref(), held) {
                return Resolution::Stale;
            }
            if !matches!(st.session_state, SessionState::Conflicted(_)) {
                return Resolution::Failed;
            }
            let SessionState::Conflicted(conflict) = st.set_session_state(SessionState::Dirty {
                since: Instant::now(),
            }) else {
                unreachable!("the session was seen in conflict under its state lock");
            };
            let kept = (st.flushed_mtime_ns, st.flushed_size, st.baseline.verbatim);
            st.flushed_mtime_ns = conflict.disk_mtime_ns;
            st.flushed_size = None;
            // Keep-mine overwrites the disk side the conflict holds, not the
            // baseline: the forced flush writes over the file only while it
            // holds the bytes the look found there, at that side's time.
            st.baseline.verbatim = false;
            st.overwrite_over = found.and_then(|found| found.text);
            st.flush_now = true;
            (conflict, kept.0, kept.1, kept.2)
        };
        let (written, io) = flush_session_locked(self, workspace, self_writes, io).await;
        if !written {
            let mut st = self.lock_state();
            // Dirty still, or observing the disk the failed write met, as
            // the document session's overwrite judges it.
            if matches!(
                st.session_state,
                SessionState::Dirty { .. }
                    | SessionState::Observing {
                        dirty_since: Some(_),
                        ..
                    }
            ) {
                st.flushed_mtime_ns = flushed_mtime_ns;
                st.flushed_size = flushed_size;
                st.baseline.verbatim = verbatim;
                let mut conflict = conflict;
                conflict.authority_version = st.version;
                st.set_session_state(SessionState::Conflicted(conflict));
                st.flush_now = false;
            }
        }
        if let Err(error) = self.persist_record_under(workspace, Some(io.cover())).await {
            tracing::warn!(error = %error, path = %self.path, "persist scene recovery failed");
        }
        if !written {
            return Resolution::Failed;
        }
        let st = self.lock_state();
        let frame = snapshot_frame(&self.path, &st, None);
        st.fan(&frame);
        Resolution::Resolved
    }

    /// [`Self::overwrite_conflict_under`] for a test that drives the session
    /// outside its registry's gate.
    #[cfg(test)]
    pub(crate) async fn overwrite_conflict(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        editors: &Freezes,
        chosen: &ChosenOver,
    ) -> Resolution {
        let cover = crate::path_gate::doc_sessions::test_cover(&self.path).await;
        self.overwrite_conflict_under(workspace, self_writes, editors, chosen, cover)
            .await
    }

    /// First half of a flush: serialize the file form and capture the
    /// token under the lock. Returns None when there is nothing to
    /// flush. Clears `flush_now` either way.
    fn begin_flush(&self) -> Option<FlushJob> {
        let mut st = self.lock_state();
        st.flush_now = false;
        // An overwrite's bytes are its own flush's alone, written or not.
        let overwrite_over = st.overwrite_over.take();
        st.session_state.dirty_since()?;
        st.flush_epoch_version = st.version;
        // The baseline names the bytes last committed to or adopted
        // from disk, and is what makes a matching mtime verifiable.
        // Only offer it while its token still agrees with the
        // session's: the reconcile echo path adopts a fresh token
        // without moving the baseline, and claiming stale bytes are on
        // disk would manufacture a conflict out of nothing.
        let expected_disk = overwrite_over.or_else(|| {
            (st.baseline.verbatim && st.baseline.mtime_ns == st.flushed_mtime_ns)
                .then(|| st.baseline.content.clone())
        });
        Some(FlushJob {
            text: st.scene.serialize_file(),
            expected_mtime_ns: st.flushed_mtime_ns,
            expected_disk,
            epoch: st.version,
        })
    }

    /// Second half of a successful flush: adopt the fresh token, note
    /// the flushed file form in the echo ring, clear dirty only if no
    /// mutation landed while the write was in flight, and fan the
    /// flush state.
    fn finish_flush(&self, epoch: u64, stat: &FileStat, content: &str) {
        let mut st = self.lock_state();
        st.flushed_mtime_ns = stat.mtime_ns;
        st.flushed_size = stat.mtime_ns.map(|_| stat.size);
        let flushed_hash = content_hash(content);
        st.disk_echo.note_written(flushed_hash);
        st.clear_flush_failures();
        st.baseline = DurableBaseline {
            content: content.to_string(),
            content_hash: flushed_hash,
            mtime_ns: stat.mtime_ns,
            authority_version: epoch,
            // We wrote exactly these bytes.
            verbatim: true,
        };
        st.write_budget = semantic_write_budget(Some(stat.size));
        if st.version == epoch {
            st.clear_after_flush();
        }
        let frame = flush_frame(&st);
        st.fan(&frame);
    }

    /// A flush did not reach the disk: every attachment hears it from the
    /// first failure, and attaches hear it again while failures persist.
    fn note_flush_failure(&self, message: String) {
        let mut st = self.lock_state();
        st.flush_failures += 1;
        st.fan(&flush_error_frame(&message));
        st.last_flush_error = Some(message);
    }

    /// Whether the session's scene is not settled on disk: dirty, or held
    /// in a conflict.
    fn holds_unwritten_text(&self) -> bool {
        self.lock_state().session_state.is_dirty()
    }

    /// The size of the file the session last wrote or read, beside its
    /// token; none where it holds no token.
    pub(crate) fn flushed_size(&self) -> Option<u64> {
        self.lock_state().flushed_size
    }

    /// Whether the file is gone and the session holds nothing it lacks: the
    /// state in which it takes no push.
    pub(crate) fn is_removed(&self) -> bool {
        matches!(self.lock_state().session_state, SessionState::Removed)
    }

    /// Whether a move or a delete holds this session ([`MoveState`]), read
    /// under the state lock: a reconcile then leaves it as it is, its fold owed
    /// (`fold_owed`) for the flusher's tick once the hold has ended, as a
    /// document session's reconcile leaves one.
    fn owes_fold_while_held(&self) -> bool {
        let mut st = self.lock_state();
        let held = st.held_by_move();
        st.fold_owed |= held;
        held
    }

    /// The baseline hash of the conflict the session holds, if it holds one.
    fn conflict_baseline(&self) -> Option<u64> {
        match &self.lock_state().session_state {
            SessionState::Conflicted(conflict) => Some(conflict.baseline_version),
            _ => None,
        }
    }
}

/// The flush frame that reports a write that did not reach the disk.
fn flush_error_frame(message: &str) -> String {
    serialize(&ServerFrame::Flush {
        dirty: true,
        mtime_ns: None,
        size: None,
        error: Some(message.to_string()),
    })
}

/// What a conflicted session's flush says.
const CONFLICT_FLUSH_ERROR: &str =
    "the file changed on disk and conflicts with this drawing; nothing is written until the conflict is resolved";

/// What `close_all` says of a session whose scene it could not write.
const CLOSED_UNWRITTEN_ERROR: &str =
    "the drawing session closed before its scene was written to the file";

/// What `close_all` says of a session it keeps open, its scene in neither
/// its file nor its record.
const KEPT_UNWRITTEN_ERROR: &str =
    "the drawing is not written to the file and no recovery copy holds it; the session stays open";

/// What a socket says at the end of its shutdown grace of a session whose
/// close has not reached it and whose scene its file does not hold: nothing
/// told the page whether the server kept that drawing.
const UNCONFIRMED_AT_SHUTDOWN_ERROR: &str = "the server shut down before it could say whether \
     this drawing reached its file or a recovery copy: it may be lost on the server, and this \
     page may hold the only copy; save a copy to keep it";

/// [`UNCONFIRMED_AT_SHUTDOWN_ERROR`] at a close of the workspace (a
/// turn-off, a removal), where the server lives on.
const UNCONFIRMED_AT_CLOSE_ERROR: &str = "the workspace closed before the server could say \
     whether this drawing reached its file or a recovery copy: it may be lost on the server, and \
     this page may hold the only copy; save a copy to keep it";

/// What a shutdown's close says of a session whose scene reached neither its
/// file nor its record, before `closed`: the server lets it go, and the page
/// holds the only copy.
const LOST_UNWRITTEN_ERROR: &str = "the workspace closed before this drawing reached its file or \
     a recovery copy: the drawing is lost on the server, and this page holds the only copy; save \
     a copy to keep it";

/// [`LOST_UNWRITTEN_ERROR`] at the process's exit (a restart, an upgrade, a
/// quit), where the workspace is not closed.
const LOST_AT_EXIT_ERROR: &str = "the server shut down before this drawing reached its file or \
     a recovery copy: the drawing is lost on the server, and this page holds the only copy; save \
     a copy to keep it";

/// What a shutdown's close that ends as `end` tells a board whose drawing it
/// lets go: [`LOST_AT_EXIT_ERROR`] at the process's exit,
/// [`LOST_UNWRITTEN_ERROR`] otherwise.
fn lost_error(end: CloseEnd) -> &'static str {
    if end == CloseEnd::Exit {
        LOST_AT_EXIT_ERROR
    } else {
        LOST_UNWRITTEN_ERROR
    }
}

struct FlushJob {
    text: String,
    expected_mtime_ns: Option<i64>,
    /// The bytes the session believes are on disk, when it can vouch
    /// for them; the CAS verifies a matching mtime against these.
    expected_disk: Option<String>,
    epoch: u64,
}

impl SceneAttachHandle {
    /// The flush error a socket sends its page at the end of its shutdown
    /// grace when the session's close has not reached it, as the document
    /// handle's: `None` while the file holds the session's scene, and words
    /// that say what stopped, the server or the workspace.
    pub(crate) fn unconfirmed_at_shutdown(&self, stop: StopKind) -> Option<String> {
        let st = self.session.lock_state();
        st.session_state.is_dirty().then(|| {
            flush_error_frame(match stop {
                StopKind::Exit => UNCONFIRMED_AT_SHUTDOWN_ERROR,
                StopKind::Close => UNCONFIRMED_AT_CLOSE_ERROR,
            })
        })
    }

    /// Whether the session's close told this attachment `closed`, which
    /// stops its board: its socket then closes as at the end of live
    /// editing, also at the process's exit.
    pub(crate) fn told_closed(&self) -> bool {
        self.session.lock_state().told_closed
    }

    #[cfg(test)]
    pub fn attach_id(&self) -> u64 {
        self.attach_id
    }

    #[cfg(test)]
    pub fn session(&self) -> &Arc<SceneSession> {
        &self.session
    }

    /// The per-attachment frame stream, taken once by the socket pump.
    /// Every frame is a complete serialized `ServerFrame`.
    pub fn take_frames(&mut self) -> mpsc::UnboundedReceiver<String> {
        self.frames.take().expect("scene attach frames taken twice")
    }

    /// Freeze the answer prefix before a direct socket error. A move
    /// terminal already queued under this lock wins. A later one cannot
    /// overtake the error while the socket drains earlier answers.
    pub(super) fn cut_answers(&self, frames: &mut mpsc::UnboundedReceiver<String>) -> bool {
        let st = self.session.lock_state();
        frames.close();
        st.attaches.contains_key(&self.attach_id)
    }

    pub(crate) fn enable_replace_retry(&mut self) {
        self.replace_retry = true;
    }

    /// A second replace can overtake a receipt and requires its own
    /// round trip. Each socket answers only its own challenge.
    pub(crate) fn replace_seen(&self, replace: u64) {
        let mut st = self.session.lock_state();
        if !self.replace_retry || st.replace_id != replace {
            return;
        }
        if let Some(sink) = st.attaches.get_mut(&self.attach_id) {
            if sink.fence == ReplaceFence::Challenged {
                sink.fence = ReplaceFence::Clear;
            }
        }
    }

    /// A released board cannot answer a challenge. A live peer gets it in
    /// order after any updates, and can offer the same push again.
    fn challenge_replace(&self, st: &mut SceneState) -> Result<bool, PushError> {
        let sink = st
            .attaches
            .get_mut(&self.attach_id)
            .ok_or(PushError::Closed)?;
        if sink.fence == ReplaceFence::Clear {
            return Ok(false);
        }
        // At saturation the counter can no longer distinguish receipts.
        if !self.replace_retry || st.replace_id == u64::MAX {
            return Err(PushError::Replaced);
        }
        sink.fence = ReplaceFence::Challenged;
        let _ = sink.outbox.send(serialize(&ServerFrame::RetryPush {
            replace: st.replace_id.to_string(),
        }));
        Ok(true)
    }

    /// Merge one push unless challenged. Accepted values fan to the
    /// other attachments and the sender gets `push-ok`, both enqueued under the same
    /// lock. A fully discarded push still acks (the sender's elements
    /// lost the merge everywhere, nothing to fan), and the ack says
    /// that the push changed nothing. An Err means the
    /// route should answer an `error` frame and drop this attachment;
    /// the authority scene is untouched (the push is all-or-nothing). An
    /// attachment whose generation the gate has left, by a reset or an
    /// import that began another since its attach, takes none, as a frozen
    /// registry takes none ([`PushError::Resetting`]). A session in the
    /// removed state takes none ([`PushError::Removed`]), nor
    /// does one a move or a delete holds, from its flag on
    /// ([`PushError::Moving`]): either sets its flag under the state lock this
    /// push holds to its end, so a push that took the lock first is in the
    /// scene the move writes or the delete settles, and one that takes it
    /// after the flag is refused.
    pub fn push(
        &self,
        elements: Vec<serde_json::Value>,
        app_state: Option<serde_json::Value>,
        files: Option<serde_json::Value>,
    ) -> Result<(), PushError> {
        let mut st = self.session.lock_state();
        if self.session.closed.load(Ordering::Relaxed) {
            return Err(PushError::Closed);
        }
        if self.registry.freezes.held() {
            return Err(PushError::Resetting);
        }
        // A push takes no admission, so it is accepted only while the gate
        // is open in the generation its attach was admitted in: once a reset
        // or an import began another, a busy restore of the same workspace
        // included, the attachment takes no edit and its canvas attaches
        // again. Checked under the state lock, before anything changes.
        if !self.registry.gate.open_in(self.generation) {
            return Err(PushError::Resetting);
        }
        // A move or a delete holds the session: the canvas dials again, as a
        // document's page does. A session removed before the flag was set is
        // held all the same.
        if st.held_by_move() {
            return Err(PushError::Moving);
        }
        // A removed session takes no elements: they would be a scene its
        // file lacks, which a flush would write as the file again.
        if matches!(st.session_state, SessionState::Removed) {
            return Err(PushError::Removed);
        }
        if self.challenge_replace(&mut st)? {
            return Ok(());
        }
        let write_budget = st.write_budget;
        let applied = st
            .scene
            .apply_push_with_limit(elements, app_state, files, write_budget)?;
        let changed = !applied.is_empty();
        if changed {
            st.version += 1;
            let frame = update_frame(st.version, applied);
            st.fan_except(self.attach_id, &frame);
            st.mark_dirty();
            st.recovery_pending = true;
        }
        #[cfg(test)]
        self.registry.gate.test_witness().record(Entry::Push {
            origin: self.origin,
            generation: self.generation,
            attach_id: self.attach_id,
            path: self.session.path.clone(),
            version: st.version,
        });
        let ok = serialize(&ServerFrame::PushOk {
            version: st.version,
            changed,
        });
        st.send_to(self.attach_id, ok);
        Ok(())
    }

    /// Pointer moved: store for future snapshots and fan to the OTHER
    /// attachments (the owner knows its own pointer). Canvas
    /// coordinates are unbounded floats; nothing to clamp.
    pub fn cursor(&self, x: f64, y: f64, tool: Option<String>, selected: Option<Vec<String>>) {
        let mut st = self.session.lock_state();
        let Some(window_id) = st
            .attaches
            .get(&self.attach_id)
            .map(|s| s.window_id.clone())
        else {
            return;
        };
        let frame = serialize(&ServerFrame::Cursor {
            id: self.attach_id,
            w: window_id.clone(),
            x,
            y,
            tool: tool.clone(),
            selected: selected.clone(),
        });
        st.cursors.insert(
            self.attach_id,
            CursorPos {
                window_id,
                x,
                y,
                tool,
                selected,
            },
        );
        st.fan_except(self.attach_id, &frame);
    }
}

impl Drop for SceneAttachHandle {
    fn drop(&mut self) {
        if let Some(client) = &self.client {
            self.registry
                .lock_sessions()
                .boards
                .detach(self.generation, client, self.attach_id);
        }
        let mut st = self.session.lock_state();
        let _removed = st.attaches.remove(&self.attach_id).is_some();
        if st.cursors.remove(&self.attach_id).is_some() {
            let frame = serialize(&ServerFrame::CursorGone { id: self.attach_id });
            st.fan(&frame);
        }
        let last = st.attaches.is_empty();
        let asked = last && !self.session.closed.load(Ordering::Relaxed);
        if asked {
            self.session
                .detached_at
                .store(now_unix_millis(), Ordering::Relaxed);
            st.flush_now = true;
        }
        #[cfg(test)]
        if _removed {
            self.registry.gate.test_witness().record(Entry::Detach {
                origin: self.origin,
                generation: self.generation,
                attach_id: self.attach_id,
                path: self.session.path.clone(),
                dirty: st.session_state.is_dirty(),
                asked,
            });
        }
        drop(st);
        self.session.attach_count.fetch_sub(1, Ordering::Relaxed);
        if last {
            self.registry.flush_wake.notify_one();
        }
    }
}

impl Default for SceneRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneRegistry {
    /// A registry with an open gate of its own.
    pub fn new() -> Self {
        let gate = PathGate::new();
        gate.enable();
        Self::with_gate(gate)
    }

    /// A registry that builds its sessions under the tenant's `gate`.
    pub(crate) fn with_gate(gate: Arc<PathGate>) -> Self {
        Self {
            sessions: Arc::default(),
            flush_wake: Notify::new(),
            next_attach_id: AtomicU64::new(1),
            registrations: AtomicU64::new(0),
            freezes: Arc::default(),
            gate,
            notices: Mutex::new(Vec::new()),
            #[cfg(test)]
            read_gate: Mutex::new(None),
        }
    }

    /// Hold the next first attach once it holds its path's lock, before its
    /// disk read, as the document registry's.
    #[cfg(test)]
    pub(crate) fn test_hold_next_read(&self, gate: crate::path_gate::doc_sessions::RecordGate) {
        *self
            .read_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_read_gate(&self) {
        let gate = self
            .read_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// Refuse every push, and every classic write a session would take,
    /// until the returned share of the freeze drops; as the document
    /// registry's.
    pub(crate) fn freeze(&self) -> FreezeHold {
        self.freezes.hold()
    }

    /// The registry's freeze, for a classic write to read under its
    /// session's state lock ([`SceneSession::apply_http_replace`]).
    pub(crate) fn freezes(&self) -> &Freezes {
        &self.freezes
    }

    /// What the open-time loads recovered as a conflict or a draft, while
    /// it holds: a conflict's notice ends with the conflict it tells of.
    pub(crate) fn recovery_notices(&self) -> Vec<RecoveryNotice> {
        let mut kept = self
            .notices
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        kept.retain(|kept| {
            kept.holds(|path| {
                self.get(path)
                    .and_then(|session| session.conflict_baseline())
            })
        });
        kept.iter().map(|kept| kept.notice.clone()).collect()
    }

    /// [`Self::recovery_notices`], after a look on the disk of `workspace`
    /// at what each tells of: a notice whose draft or set-aside record is
    /// gone ends. Blocking.
    pub(crate) fn recovery_notices_on_disk(&self, workspace: &Workspace) -> Vec<RecoveryNotice> {
        crate::path_gate::collab_sessions::notices_still_there(
            &self.notices,
            self.recovery_notices(),
            workspace,
        )
    }

    #[cfg(test)]
    pub(crate) fn test_note_recovery(&self, notice: RecoveryNotice) {
        self.notices
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(KeptNotice::of(notice));
    }

    /// Forget the notices: their records and drafts were wiped.
    pub(crate) fn clear_recovery_notices(&self) {
        self.notices
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, SceneMap> {
        // A poisoned registry still contains memory-safe session entries;
        // recover so cleanup and later requests continue from that state.
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The live session for a path, if any (the GET/PUT diverts and
    /// the reconciler key on this).
    pub fn get(&self, path: &str) -> Option<Arc<SceneSession>> {
        self.lock_sessions()
            .sessions
            .get(path)
            .filter(|s| !s.closed.load(Ordering::Relaxed))
            .cloned()
    }

    fn sessions_snapshot(&self) -> Vec<Arc<SceneSession>> {
        self.lock_sessions().sessions.values().cloned().collect()
    }

    /// [`Self::attach_in`] in the gate's generation read at the call: a
    /// test's stand-in for a canvas's dial.
    #[cfg(test)]
    pub async fn attach(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        path: &str,
        window_id: &str,
    ) -> Result<SceneAttachHandle, AttachError> {
        self.attach_in(
            workspace,
            path,
            window_id,
            self.gate.test_generation(),
            None,
        )
        .await
    }

    /// Attach to the session for `path`, creating it from disk on the
    /// first attachment. The returned handle's frame stream already
    /// carries the full snapshot, enqueued under the same lock that
    /// registers the attachment, so no update can slip in between.
    ///
    /// The attach is admitted in the generation `expected` its dial was
    /// minted in, so a dial minted before a reset or an import began another
    /// is busy and registers nothing; the handle keeps `expected` for its
    /// pushes.
    ///
    /// Run in the caller's operation, or as one of its own from a bare test
    /// body.
    pub(in crate::path_gate) async fn attach_in(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        path: &str,
        window_id: &str,
        expected: u64,
        board: Option<Board<'_>>,
    ) -> Result<SceneAttachHandle, AttachError> {
        path_gate::entry(self.attach_admitted(workspace, path, window_id, expected, board)).await
    }

    async fn attach_admitted(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        path: &str,
        window_id: &str,
        expected: u64,
        board: Option<Board<'_>>,
    ) -> Result<SceneAttachHandle, AttachError> {
        // One spelling of a path, as the document registry keys on.
        let path =
            &chan_workspace::fs_ops::rel_path_text(&chan_workspace::fs_ops::validate_rel(path)?);
        let mut retried = false;
        loop {
            // Every attach is admitted to its path, a live session's as a
            // first one's, as a document's is, and registers on a live
            // session only under the lease; a session a move or a delete holds
            // answers busy first, and a removed one is attached to once the
            // disk has been looked at. A first attach holds the admission from
            // before the disk read through the insert (see the doc_sessions
            // module doc). The read itself runs outside every other lock (it
            // enforces the text gate and valid UTF-8; the scene cap is
            // checked here since a session must never hold a scene its flush
            // could not represent).
            let (lease, ()) = self
                .gate
                .admit_fenced(
                    Op::Attach,
                    expected,
                    None,
                    || Ok::<_, std::convert::Infallible>(vec![path.to_owned()]),
                    |_| Ok(Some(())),
                )
                .await
                .map_err(|refused| match refused {
                    Refused::Busy => AttachError::Busy,
                    Refused::Held(_) if board.is_some() => AttachError::MoveUnverified,
                    Refused::Held(_) => AttachError::Task("cannot verify the moved drawing".into()),
                    Refused::Failed(never) => match never {},
                })?;
            if let Some(board) = board {
                let sample = self.lock_sessions().boards.sample(expected, board)?;
                if let Some(binding) = sample {
                    let admission = (binding.session.path == *path).then_some(lease);
                    if let Some(handle) = self
                        .resume_board(
                            workspace, path, window_id, expected, board, binding, admission,
                        )
                        .await?
                    {
                        return Ok(handle);
                    }
                    if retried {
                        return Err(AttachError::Busy);
                    }
                    retried = true;
                    continue;
                }
            }
            let board = board.map(|board| (board, None));
            // A move or a delete holds the session: the canvas dials again and
            // meets the session the hold leaves, with nothing folded in, loaded
            // or registered. From here to its registration the attach holds the
            // path's key, under which alone a hold is set, so no later look of
            // the attach meets one. A delete holds the key to its settle; a
            // move's hold outlives the move's keys, and from the move's seal to
            // its settle the move's fence refuses a second attach at its
            // admission.
            if self
                .get(path)
                .is_some_and(|session| session.lock_state().held_by_move())
            {
                return Err(AttachError::Busy);
            }
            let removed = self
                .lock_sessions()
                .sessions
                .get(path)
                .filter(|session| session.is_removed())
                .cloned();
            if let Some(session) = removed {
                // A file back at a removed session's path folds in before
                // the page attaches, under the attach's lease; parity with
                // doc_sessions.
                match path_presence(workspace, path).await {
                    Presence::Regular => {
                        reconcile_session_under(&session, workspace, lease.share()).await
                    }
                    Presence::Uncertain => return Err(AttachError::Busy),
                    Presence::Absent | Presence::NonRegular => {}
                }
            }
            {
                let mut map = self.lock_sessions();
                if let Some(session) = map.sessions.get(path).cloned() {
                    if let Some(handle) =
                        self.register_attach(&mut map, session, window_id, expected, board)?
                    {
                        return Ok(handle);
                    }
                }
            }
            #[cfg(test)]
            self.wait_at_read_gate().await;
            let ws = Arc::clone(workspace);
            let read_path = path.to_string();
            let job = lease.share();
            // The session is built where the disk was read, on the pool, as a
            // document's is: the parse, a record's merge and the record's
            // size check grow with the drawing. The job holds a share of the
            // lease until it returns, so a caller dropped meanwhile lets the
            // path go only once the read and the record's work have ended.
            let (built, set_aside) = tokio::task::spawn_blocking(move || {
                let _job = job;
                let recovery::Load {
                    record: recovery,
                    aside: mut set_aside,
                    ..
                } = recovery::load(&ws, RecoveryKind::Scene, &read_path)?;
                // A record whose drawing this reader cannot read is set
                // aside as any record it cannot use.
                let recovery = match recovery.map(|record| usable_scene_record(&read_path, record))
                {
                    Some(Ok(record)) => Some(record),
                    Some(Err(reason)) => {
                        set_aside.extend(recovery::set_aside(
                            &ws,
                            RecoveryKind::Scene,
                            &read_path,
                            &reason,
                        )?);
                        None
                    }
                    None => None,
                };
                let seed = scene_seed_read(&ws, &read_path, recovery, false)?;
                Ok::<_, ChanError>((build_attached(&read_path, seed), set_aside))
            })
            .await
            .map_err(|e| AttachError::Task(e.to_string()))??;
            if !set_aside.is_empty() {
                self.keep_notices(
                    set_aside
                        .iter()
                        .map(|aside| KeptNotice::of(aside.notice()))
                        .collect(),
                );
            }
            let session = built?;

            let mut map = self.lock_sessions();
            match map.sessions.get(path) {
                Some(existing) if !existing.closed.load(Ordering::Relaxed) => {
                    let session = existing.clone();
                    if let Some(handle) =
                        self.register_attach(&mut map, session, window_id, expected, board)?
                    {
                        return Ok(handle);
                    }
                    // Raced a close between the lookups; start over.
                }
                _ => {
                    let session = Arc::new(session);
                    let handle = self
                        .register_attach(
                            &mut map,
                            Arc::clone(&session),
                            window_id,
                            expected,
                            board,
                        )?
                        .expect("fresh session cannot be closed under the map lock");
                    map.sessions.insert(path.to_string(), session);
                    self.registrations.fetch_add(1, Ordering::Release);
                    return Ok(handle);
                }
            }
        }
    }

    /// The load every open makes ([`Self::load_recoveries_with`] and
    /// [`GoneFiles::Draft`]) in the gate's generation read at the call: a
    /// test's stand-in for a workspace's open, a top-level operation of the
    /// path gate's checks wherever the test runs it.
    #[cfg(test)]
    pub(crate) async fn load_recoveries(&self, workspace: &Arc<Workspace>) {
        path_gate::top_level(self.load_recoveries_with(
            workspace,
            GoneFiles::Draft,
            self.gate.test_generation(),
        ))
        .await;
    }

    /// [`Self::load_records`] in the generation `expected`, as the document
    /// registry's load is admitted, run in the caller's operation, or as one
    /// of its own from a bare test body.
    pub(crate) async fn load_recoveries_with(
        &self,
        workspace: &Arc<Workspace>,
        gone: GoneFiles,
        expected: u64,
    ) {
        path_gate::entry(self.load_records(workspace, gone, expected)).await;
    }

    /// Load every drawing record a previous process left, before the
    /// workspace serves a request; the document registry's
    /// [`load_recoveries_with`](crate::path_gate::doc_sessions::DocRegistry::load_recoveries_with)
    /// rule, for scenes. A record whose drawing this reader cannot read is
    /// set aside as any record it cannot use. Each path's admission, as
    /// recovery, also through a closed gate, is awaited without a thread, and
    /// only then is that record's filesystem work a job of the blocking pool,
    /// as the document registry's load does. An admission that ends busy
    /// leaves its record for a later open, as a load that fails does. The
    /// job holds a share of the path's lease until it returns, so an open
    /// whose task is aborted meanwhile lets no other work on the path past
    /// the key while the job can still write.
    async fn load_records(&self, workspace: &Arc<Workspace>, gone: GoneFiles, expected: u64) {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::Recoveries);
        let listed = Arc::clone(workspace);
        let paths =
            match tokio::task::spawn_blocking(move || recovery::list(&listed, RecoveryKind::Scene))
                .await
            {
                Ok(Ok(paths)) => paths,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "listing scene recovery records failed");
                    Vec::new()
                }
                Err(error) => {
                    tracing::warn!(%error, "listing scene recovery records failed");
                    Vec::new()
                }
            };
        let mut notices = Vec::new();
        for path in paths {
            if self.get(&path).is_some() {
                continue;
            }
            let lease = match self
                .gate
                .admit(Op::Recover, expected, vec![path.clone()], None)
                .await
            {
                Ok(lease) => lease,
                Err(Busy) => {
                    tracing::warn!(
                        path,
                        "the path was busy; its scene recovery record waits for a later open"
                    );
                    continue;
                }
            };
            if self.get(&path).is_some() {
                continue;
            }
            let (loading, at, job) = (Arc::clone(workspace), path.clone(), lease.share());
            let loaded = match tokio::task::spawn_blocking(move || {
                let _job = job;
                load_recovery(&loading, &at, gone, false)
            })
            .await
            {
                Ok(Ok(loaded)) => loaded,
                Ok(Err(error)) => {
                    tracing::warn!(path, %error, "loading a scene recovery record failed");
                    continue;
                }
                Err(error) => {
                    tracing::warn!(path, %error, "loading a scene recovery record failed");
                    continue;
                }
            };
            if let Some(session) = loaded.session {
                self.lock_sessions()
                    .sessions
                    .insert(path, Arc::new(session));
            }
            notices.extend(loaded.notices);
        }
        let looked_at = Arc::clone(workspace);
        if let Ok(unusable) =
            tokio::task::spawn_blocking(move || recovery::unusable(&looked_at, RecoveryKind::Scene))
                .await
        {
            notices.extend(unusable.iter().map(|aside| KeptNotice::of(aside.notice())));
        }
        self.keep_notices(notices);
    }

    fn keep_notices(&self, notices: Vec<KeptNotice>) {
        keep_notices(
            &mut self
                .notices
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            notices,
        );
    }

    /// Register an attachment on `session` and enqueue its snapshot.
    /// None when the session is closed (caller retries against the
    /// map). Callers hold the registry map lock, which is what makes
    /// the closed check race-free against the reaper and `close_all`.
    ///
    /// The handle keeps `expected`, the generation the attach was admitted
    /// in, which every push of the attachment is accepted in.
    fn register_attach(
        self: &Arc<Self>,
        map: &mut SceneMap,
        session: Arc<SceneSession>,
        window_id: &str,
        expected: u64,
        board: Option<(Board<'_>, Option<&Binding>)>,
    ) -> Result<Option<SceneAttachHandle>, AttachError> {
        let attach_id = self.next_attach_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        let mut st = session.lock_state();
        if session.closed.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some((board, proved)) = board {
            map.boards
                .bind(expected, board, &session, attach_id, proved)?;
        }
        let client = board.map(|(b, _)| b.client.to_owned());
        let _ = tx.send(snapshot_frame(&session.path, &st, client.clone()));
        // A failed write and a removal are states, not events: a canvas
        // that attaches after the frame that announced one hears it here.
        if let Some(error) = &st.last_flush_error {
            let _ = tx.send(flush_error_frame(error));
        }
        if matches!(st.session_state, SessionState::Removed) {
            let _ = tx.send(serialize(&ServerFrame::Removed));
        }
        st.attaches.insert(
            attach_id,
            AttachSink {
                client: client.clone(),
                outbox: tx,
                window_id: window_id.to_string(),
                fence: ReplaceFence::Clear,
            },
        );
        drop(st);
        session.attach_count.fetch_add(1, Ordering::Relaxed);
        session.detached_at.store(0, Ordering::Relaxed);
        Ok(Some(SceneAttachHandle {
            client,
            registry: Arc::clone(self),
            session,
            attach_id,
            #[cfg(test)]
            origin: witness::origin(),
            replace_retry: false,
            frames: Some(rx),
            generation: expected,
        }))
    }

    /// One flusher sweep: flush every session that is due (debounce
    /// elapsed or flush requested).
    ///
    /// As the document registry's sweep, it never waits for a path: a session
    /// that owes work is tried at the path gate without waiting, and one
    /// whose path is busy keeps what it owes for the next tick, in its state:
    /// its scene's change (`dirty_since`) or the flush asked for
    /// (`flush_now`), and the record write owed (`recovery_pending`). A
    /// session a move or a delete holds ([`MoveState`]) is passed over once
    /// admitted and keeps what it owes the same way, for a tick once the hold
    /// has ended.
    ///
    /// Each try is made in the generation `expected`, the one the flusher
    /// read with `workspace` from the workspace cell ([`read_cell`]): a gate
    /// that has left it admits none of them, and every session keeps what it
    /// owes for a tick that reads the cell again.
    pub(in crate::path_gate) async fn flush_pass_in(
        &self,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        expected: u64,
    ) {
        path_gate::entry(self.flush_due(workspace, self_writes, expected)).await;
    }

    /// [`Self::flush_pass_in`] in the gate's generation read at the call: the
    /// sweep as a test runs it.
    #[cfg(test)]
    pub async fn flush_pass(&self, workspace: &Arc<Workspace>, self_writes: &SelfWrites) {
        self.flush_pass_in(workspace, self_writes, self.gate.test_generation())
            .await;
    }

    async fn flush_due(&self, workspace: &Arc<Workspace>, self_writes: &SelfWrites, expected: u64) {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::SceneFlusher);
        for session in self.sessions_snapshot() {
            let (due, recovery_pending) = {
                let st = session.lock_state();
                let due = st.flush_now
                    || st
                        .session_state
                        .dirty_since()
                        .is_some_and(|since| since.elapsed() >= SCENE_FLUSH_DEBOUNCE);
                #[cfg(test)]
                if due || st.session_state.is_dirty() || st.recovery_pending {
                    if let Some(Origin::Background {
                        spawner: Spawner::SceneFlusher,
                        pass,
                    }) = witness::origin()
                    {
                        self.gate.test_witness().record(Entry::Sample {
                            pass,
                            path: session.path.clone(),
                            flush_now: st.flush_now,
                            due,
                        });
                    }
                }
                (due, st.recovery_pending)
            };
            if !(due || recovery_pending) {
                continue;
            }
            let Some(cover) = self.gate.try_admit(Op::Flush, expected, &session.path) else {
                continue;
            };
            // A move or a delete holds the session: what it owes stays in its
            // state for a tick once the hold has ended.
            if session.lock_state().held_by_move() {
                continue;
            }
            if due {
                flush_session_under(&session, workspace, self_writes, cover).await;
            } else {
                session
                    .persist_pending_recovery_under(workspace, cover)
                    .await;
            }
        }
    }

    /// Drop sessions that have been fully detached past the grace
    /// window and hold nothing unflushed. Marks them closed under the
    /// map lock so a concurrent attach either finds them gone or sees
    /// the closed flag and reseeds.
    ///
    /// As the document registry's reaper
    /// ([`DocRegistry::reap_pass_in`](crate::path_gate::doc_sessions::DocRegistry::reap_pass_in)),
    /// in the path gate's order: each session the pass looked at is tried at
    /// the gate without waiting, then its `io_lock` and record lock, and one
    /// whose path is busy or whose write is in flight is left for a later
    /// pass. Under the map lock the session must still be the map's at its
    /// path, and under its state lock it is judged as before: detached past
    /// the grace, clean, with a record that says its state, and held by no
    /// move or delete ([`MoveState`]), whose hold leaves it open. Each
    /// session is tried in the generation `expected`, the one the flusher
    /// read from the workspace cell: a gate that has left it admits none.
    pub(in crate::path_gate) fn reap_pass_in(&self, expected: u64) {
        path_gate::entry_now(|| self.reap_detached(expected));
    }

    /// [`Self::reap_pass_in`] in the gate's generation read at the call: the
    /// reaper as a test runs it.
    #[cfg(test)]
    pub fn reap_pass(&self) {
        self.reap_pass_in(self.gate.test_generation());
    }

    fn reap_detached(&self, expected: u64) {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::SceneFlusher);
        let now = now_unix_millis();
        self.lock_sessions().boards.expire();
        for session in self.sessions_snapshot() {
            // A reader or writer can still be between lookup and use; the
            // next pass looks again.
            let Some(_path) = self.gate.try_admit(Op::Reap, expected, &session.path) else {
                continue;
            };
            // Left for a later pass while a write of it is in flight, as
            // the document registry's reaper leaves one.
            let (Ok(_io), Ok(_record)) =
                (session.io_lock.try_lock(), session.record_lock.try_lock())
            else {
                continue;
            };
            let mut map = self.lock_sessions();
            if map.boards.pins(&session)
                || !map
                    .sessions
                    .get(&session.path)
                    .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                continue;
            }
            let st = session.lock_state();
            let detached_at = session.detached_at.load(Ordering::Relaxed);
            // Not while its record does not yet say its state, as the
            // document registry's reaper leaves one.
            if st.attaches.is_empty()
                && !st.session_state.is_dirty()
                && !st.recovery_pending
                && !st.held_by_move()
                && detached_at > 0
                && now.saturating_sub(detached_at) >= SCENE_DETACH_GRACE.as_millis() as i64
            {
                session.closed.store(true, Ordering::SeqCst);
                map.sessions.remove(&session.path);
            }
        }
    }

    /// Registry-initiated close of a tenant that lives on (a storage reset,
    /// an import): write every session's record, then flush what can be
    /// flushed, tell every attachment `closed`, and drop the sessions, as
    /// the document registry's `close_all` does, frozen for its whole run.
    /// A session whose scene did not reach the file tells its attachments
    /// so before `closed`, and its record stays for the next open. A session
    /// whose scene reached neither its file nor its record is kept open in
    /// the registry, with its attachments, and told so. The answer names
    /// both. As the document registry's close
    /// ([`close_all_admitted`](crate::path_gate::doc_sessions::DocRegistry::close_all_admitted)),
    /// each session is closed under its path's admission as lifecycle work,
    /// in the generation `expected` that the caller's root fence began, and
    /// one whose path is not admitted in time is kept open as it is and its
    /// path answered apart.
    pub(crate) async fn close_all_admitted(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        expected: u64,
    ) -> (ClosedSessions, Vec<String>) {
        path_gate::entry(self.close_sessions(
            reason,
            workspace,
            self_writes,
            CloseEnd::Keep,
            expected,
        ))
        .await
    }

    /// [`Self::close_all_admitted`] in the gate's generation read at the
    /// call, a path not admitted in time named among the kept: the close as
    /// a test reads it, a top-level operation of the path gate's checks
    /// wherever the test runs it.
    #[cfg(test)]
    pub async fn close_all(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
    ) -> ClosedSessions {
        let (mut closed, busy) = path_gate::top_level(self.close_all_admitted(
            reason,
            workspace,
            self_writes,
            self.gate.test_generation(),
        ))
        .await;
        closed.kept.extend(busy);
        closed.kept.sort();
        closed
    }

    /// The close of a tenant that is shutting down, as the document
    /// registry's: a session whose scene reached neither its file nor its
    /// record is let go, its attachments told that the drawing is lost on
    /// the server, and its caller writes every record of both kinds first.
    /// Only at a close for good (`stop`) do the pages then hear `closed`; at
    /// the process's exit they dial again once the server is back. A session
    /// whose path is not admitted in time is left as it is, its attachments
    /// and its record as they were, and named nowhere: each of its sockets
    /// tells its board, at the end of its shutdown grace, what the session
    /// shows of its scene (`SceneAttachHandle::unconfirmed_at_shutdown`), and
    /// a drawing whose outcome is not known is then told `closed`. So is
    /// every session where the gate has left the generation `expected`, the
    /// one its caller read with `workspace`: each admission is made in it.
    pub(in crate::path_gate) async fn close_all_at_shutdown_in(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        stop: StopKind,
        expected: u64,
    ) -> ClosedSessions {
        let end = match stop {
            StopKind::Close => CloseEnd::ForGood,
            StopKind::Exit => CloseEnd::Exit,
        };
        path_gate::entry(self.close_sessions("shutdown", workspace, self_writes, end, expected))
            .await
            .0
    }

    /// [`Self::close_all_at_shutdown_in`] in the gate's generation read at
    /// the call: the shutdown's close as a test runs it.
    #[cfg(test)]
    pub async fn close_all_at_shutdown(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        stop: StopKind,
    ) -> ClosedSessions {
        self.close_all_at_shutdown_in(workspace, self_writes, stop, self.gate.test_generation())
            .await
    }

    /// The body of both closes; `end` says whether a session whose scene
    /// reached neither its file nor its record is kept open or let go with
    /// its loss told, whether the close writes every record first or its
    /// caller did, as a shutdown's does, and whether the pages hear `closed`.
    /// A session whose path is not admitted in time is left as it is and its
    /// path answered apart, as the document registry's close leaves one: a
    /// close that keeps answers it, and a shutdown names it nowhere.
    async fn close_sessions(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        end: CloseEnd,
        expected: u64,
    ) -> (ClosedSessions, Vec<String>) {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::Shutdown);
        let keep = end == CloseEnd::Keep;
        let _frozen = self.freeze();
        let sessions = self.sessions_snapshot();
        // A shutdown's caller wrote every session's record of both kinds
        // before it. A record write not admitted here is the close's to make.
        if keep {
            if let Some(ws) = workspace {
                self.record_each(&sessions, ws, expected).await;
            }
        }
        let mut closed = ClosedSessions::default();
        let mut busy = Vec::new();
        for session in sessions {
            let Some(cover) = self.close_admission(&session.path, expected).await else {
                busy.push(session.path.clone());
                continue;
            };
            let failures_before = session.lock_state().flush_failures;
            let io = session.lock_io(cover).await;
            let (recorded, _io) = flush_and_record(&session, workspace, self_writes, io).await;
            // `closed` is set under the record lock, after the close's last
            // record write, as the document registry's close sets it.
            let _record = session.record_lock.lock().await;
            let mut st = session.lock_state();
            let unwritten = st.session_state.is_dirty();
            let unrecorded = unwritten && (!recorded || st.recovery_pending);
            if unrecorded && !keep {
                st.fan(&flush_error_frame(lost_error(end)));
                closed.lost.push(session.path.clone());
            } else if unwritten && st.flush_failures == failures_before {
                let error = if unrecorded {
                    KEPT_UNWRITTEN_ERROR
                } else {
                    CLOSED_UNWRITTEN_ERROR
                };
                st.fan(&flush_error_frame(error));
            }
            if unrecorded && keep {
                closed.kept.push(session.path.clone());
                continue;
            }
            if unwritten && !unrecorded {
                closed.unwritten.push(session.path.clone());
            }
            session.closed.store(true, Ordering::SeqCst);
            // A drawing carries no object id: a board that dialled again
            // after an exit would take the restarted server's scene, which
            // lacks what this one lost, as current and stop pushing the
            // elements it holds. So a drawing lost at an exit stops its board
            // too, which keeps them for a classic save.
            if end != CloseEnd::Exit || unrecorded {
                st.fan(&serialize(&ServerFrame::Closed { reason }));
                st.told_closed = true;
            }
            st.attaches.clear();
            st.cursors.clear();
            drop(st);
            let mut map = self.lock_sessions();
            if map
                .sessions
                .get(&session.path)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                map.boards.forget(&session);
                map.sessions.remove(&session.path);
            }
        }
        closed.unwritten.sort();
        closed.kept.sort();
        closed.lost.sort();
        busy.sort();
        (closed, busy)
    }

    /// `path`'s admission for a session's part in a close of the editors,
    /// as lifecycle work in the generation `expected`: None, told in the
    /// log, where the path was not admitted in time or the gate has left
    /// `expected`, and the session is left as it is.
    async fn close_admission(&self, path: &str, expected: u64) -> Option<Lease> {
        match self
            .gate
            .admit(Op::Close, expected, vec![path.to_owned()], None)
            .await
        {
            Ok(lease) => Some(lease),
            Err(Busy) => {
                tracing::warn!(
                    path,
                    "a close of the editors was not admitted to the path in time; its drawing \
                     session is left as it is, with its record"
                );
                None
            }
        }
    }

    /// Write or remove each of `sessions`' records for its state now, each
    /// under its path's admission as lifecycle work in the generation
    /// `expected`, and answer the paths not admitted, whose records are as
    /// they were. A failure is logged and leaves the record pending.
    async fn record_each(
        &self,
        sessions: &[Arc<SceneSession>],
        workspace: &Arc<Workspace>,
        expected: u64,
    ) -> Vec<String> {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::Shutdown);
        let mut busy = Vec::new();
        for session in sessions {
            let Some(cover) = self.close_admission(&session.path, expected).await else {
                busy.push(session.path.clone());
                continue;
            };
            if let Err(error) = session.persist_record_under(workspace, Some(cover)).await {
                tracing::warn!(error = %error, path = %session.path, "persist scene recovery failed");
            }
        }
        busy
    }

    /// Write or remove every session's record for its state now, before any
    /// file is written, as the document registry's `record_all_in`, each in
    /// the generation `expected`, answering the paths whose record write was
    /// not admitted in time or not in that generation.
    pub(in crate::path_gate) async fn record_all_in(
        &self,
        workspace: &Arc<Workspace>,
        expected: u64,
    ) -> Vec<String> {
        path_gate::entry(self.record_each(&self.sessions_snapshot(), workspace, expected)).await
    }

    /// Flush every session and write or remove its record for the state the
    /// flush leaves, closing none, and return the paths whose scene reached
    /// neither its file nor its record: what a removal or a turn-off asks
    /// before it closes anything, once both kinds are recorded, as the
    /// document registry's does, each admitted in the generation `expected`.
    pub(crate) async fn flush_and_record_all(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        expected: u64,
    ) -> Vec<String> {
        path_gate::entry(async {
            #[cfg(test)]
            let _pass = self.gate.test_witness().pass(Spawner::Shutdown);
            let mut unrecorded = Vec::new();
            for session in self.sessions_snapshot() {
                let Some(cover) = self.close_admission(&session.path, expected).await else {
                    unrecorded.push(session.path.clone());
                    continue;
                };
                let io = session.lock_io(cover).await;
                let (recorded, _io) = flush_and_record(&session, workspace, self_writes, io).await;
                let st = session.lock_state();
                if st.session_state.is_dirty() && (!recorded || st.recovery_pending) {
                    unrecorded.push(session.path.clone());
                }
            }
            unrecorded.sort();
            unrecorded
        })
        .await
    }

    /// [`Self::flush_all_admitted`] in the gate's generation read at the
    /// call, a path not admitted in time named among those still not on
    /// disk: the flush as a test reads it, a top-level operation of the path
    /// gate's checks wherever the test runs it.
    #[cfg(test)]
    pub async fn flush_all(
        &self,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> Vec<String> {
        let (mut unwritten, busy) = path_gate::top_level(self.flush_all_admitted(
            workspace,
            self_writes,
            self.gate.test_generation(),
        ))
        .await;
        unwritten.extend(busy);
        unwritten.sort();
        unwritten
    }

    /// Flush every session now, closing none. Returns the paths whose scene
    /// is still not on disk, and apart from them those whose path was not
    /// admitted in time, as the document registry's
    /// [`flush_all_admitted`](crate::path_gate::doc_sessions::DocRegistry::flush_all_admitted),
    /// each admitted in the generation `expected`.
    pub(crate) async fn flush_all_admitted(
        &self,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        expected: u64,
    ) -> (Vec<String>, Vec<String>) {
        path_gate::entry(async {
            #[cfg(test)]
            let _pass = self.gate.test_witness().pass(Spawner::Shutdown);
            let (mut unwritten, mut busy) = (Vec::new(), Vec::new());
            for session in self.sessions_snapshot() {
                let Some(cover) = self.close_admission(&session.path, expected).await else {
                    busy.push(session.path.clone());
                    continue;
                };
                session.lock_state().flush_now = true;
                flush_session_under(&session, workspace, self_writes, cover).await;
                if session.holds_unwritten_text() {
                    unwritten.push(session.path.clone());
                }
            }
            unwritten.sort();
            busy.sort();
            (unwritten, busy)
        })
        .await
    }

    /// An attach admitted before a folder was fenced can register
    /// between a move's inventory check and its exclusive re-entry.
    pub(in crate::path_gate) fn registrations(&self) -> u64 {
        self.registrations.load(Ordering::Acquire)
    }

    /// The paths of the live sessions at `at` or under it as a folder: those
    /// a move of `at` takes.
    pub(crate) fn paths_at_or_under(&self, at: &str) -> Vec<String> {
        self.lock_sessions()
            .sessions
            .iter()
            .filter(|(path, session)| {
                !session.closed.load(Ordering::Relaxed)
                    && crate::path_gate::collab_sessions::at_or_under(path, at)
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Flush the live session at `path` now, closing none, as
    /// [`flush_all_admitted`](Self::flush_all_admitted) flushes each, and say whether its scene
    /// is still not on disk: a write that failed, or a scene taken after it.
    /// A session in a conflict holds a scene its file lacks and writes
    /// nothing, so it is not asked to write, which would tell its pages of a
    /// failed write nobody asked them for.
    ///
    /// Under `held`, a lease its caller holds, which must cover `path`
    /// ([`Self::covering`]): one that does not is the error.
    pub(in crate::path_gate) async fn flush_path(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        held: &Lease,
    ) -> Result<bool, ChanError> {
        let cover = self.covering(held, path)?;
        let Some(session) = self.get(path) else {
            return Ok(false);
        };
        if session.conflict_baseline().is_some() {
            return Ok(true);
        }
        session.lock_state().flush_now = true;
        flush_session_under(&session, workspace, self_writes, cover).await;
        Ok(session.holds_unwritten_text())
    }

    /// A share of `held`, a lease its caller holds, for work on `path`, as
    /// the document registry's
    /// [`covering`](crate::path_gate::doc_sessions::DocRegistry::covering).
    pub(in crate::path_gate) fn covering(
        &self,
        held: &Lease,
        path: &str,
    ) -> Result<Lease, ChanError> {
        held.covering(&self.gate, path)
            .map_err(|error: Uncovered| ChanError::Io(error.to_string()))
    }

    /// Prepare the live session at `path` for a move of its file: flag it,
    /// under its state lock alone, so that a canvas's push is refused
    /// `moving` from here on ([`PushError::Moving`]) and nothing else of the
    /// session differs, whatever its state, the removed one included: its
    /// record is left as it was. The answer is the flag's token ([`Leaving`]),
    /// which the move's write turns into its mark ([`Self::write_for_move`])
    /// and its settle or its drop takes back; none where no live session is
    /// at `path`, or where it is closed by the time its state lock is had.
    ///
    /// A canvas's push runs under the same state lock to its end, so the
    /// preparation waits for nothing: what a push that took the lock first
    /// changed is in the session the move writes, and one that takes it after
    /// the flag is refused at its look. A session another move or a delete
    /// holds is [`Refused::Busy`], its hold left as it is. Nothing but the
    /// token outlives the answer. A delete's hold of the session sets this
    /// same flag ([`Self::hold_delete`]), and the delete of a folder flags
    /// each drawing under the folder, and the delete of a file on another
    /// device each drawing at the file, by this
    /// preparation, before its removal, for its hold of them once the file
    /// or the folder has gone ([`Self::hold_flagged`]).
    ///
    /// Under `held`, the move's lease, which must cover `path`
    /// ([`Self::covering`]): one that does not is [`Refused::Failed`], before
    /// anything is taken.
    pub(in crate::path_gate) fn prepare_for_move(
        &self,
        path: &str,
        held: &Lease,
    ) -> Result<Option<Leaving>, Refused<ChanError>> {
        let _cover = self.covering(held, path).map_err(Refused::Failed)?;
        let Some(session) = self.get(path) else {
            return Ok(None);
        };
        let mut st = session.lock_state();
        if session.closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if st.held_by_move() {
            return Err(Refused::Busy);
        }
        st.last_move_owner += 1;
        let owner = st.last_move_owner;
        st.move_state = Some(MoveState::Flagged { owner });
        drop(st);
        Ok(Some(Leaving {
            session: Arc::clone(&session),
            owner,
        }))
    }

    /// Hold the live drawing at each path of `paths`, in the order given, for
    /// a delete of its file ([`DeleteHold`]): its flag, set as a move's
    /// preparation sets it ([`Self::prepare_for_move`]), so that a canvas's
    /// push is refused `moving` from here on, then its io lock under a share
    /// of `held`, so that no write or reconcile of it runs until the delete
    /// settles it or lets it go. A path with no live session takes nothing.
    ///
    /// A session another token holds is [`Refused::Busy`], and a path `held`
    /// does not cover is [`Refused::Failed`]: either ends the hold, every flag
    /// it set taken back and every io lock it took let go.
    pub(in crate::path_gate) async fn hold_delete(
        &self,
        paths: &[String],
        held: &Lease,
    ) -> Result<DeleteHold, Refused<ChanError>> {
        let mut hold = DeleteHold { held: Vec::new() };
        for path in paths {
            let Some(leaving) = self.prepare_for_move(path, held)? else {
                continue;
            };
            let cover = self.covering(held, path).map_err(Refused::Failed)?;
            let io = leaving.session.lock_io(cover).await;
            hold.held.push((leaving, io));
        }
        Ok(hold)
    }

    /// Prepare `path`, at or under the destination of a create, a move or a
    /// copy, whose file the document registry's preparation proved absent
    /// ([`DocRegistry::prepare_destination`](crate::path_gate::doc_sessions::DocRegistry::prepare_destination)),
    /// for what lands there, under a share of `held`, a lease its caller
    /// holds that must cover `path` ([`Self::covering`]): one that does not
    /// is [`Refused::Failed`], before the session is looked up.
    ///
    /// No live session at `path`, or a closed one, is
    /// [`Destination::Ready`], and so is a removed one, with nothing changed:
    /// it takes no push ([`PushError::Removed`]), under the state lock a push
    /// holds, so a clean removed drawing lends its name and its reconcile or
    /// its next attach folds in the file that lands. One in a conflict is
    /// [`Destination::Occupied`], with nothing taken: no flag, no lock, no
    /// record step and no frame. Any other, its file gone from under it, is
    /// settled as a delete settles it ([`Self::hold_delete`], then
    /// [`DeleteHold::retire_removed`]) and then judged: removed, it is ready,
    /// its canvases told `removed`; in the conflict over its file's removal,
    /// holding a scene its file lacks, it is occupied. A session a move or a
    /// delete holds is held by the caller itself, since no other request holds
    /// a path under its lease: a move's own source, flagged, whose file is
    /// gone. It is settled the same way under its io lock with its flag left
    /// as it is, for the move to take back, as the document registry settles
    /// and evicts its own flagged source, and the move's seal answers for the
    /// missing source. The registry's freeze is read before the settle, and
    /// found held ends the preparation there, [`Destination::Frozen`], with
    /// nothing changed. A session another token holds is [`Refused::Busy`],
    /// its hold left as it is; a conflict whose record did not land is
    /// [`Refused::Failed`], the session kept in it.
    pub(in crate::path_gate) async fn prepare_destination(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        held: &Lease,
    ) -> Result<Destination, Refused<ChanError>> {
        let cover = self.covering(held, path).map_err(Refused::Failed)?;
        let Some(session) = self.get(path) else {
            return Ok(Destination::Ready);
        };
        let held_by_caller = {
            let st = session.lock_state();
            if session.closed.load(Ordering::SeqCst) {
                return Ok(Destination::Ready);
            }
            match st.session_state {
                SessionState::Removed => return Ok(Destination::Ready),
                SessionState::Conflicted(_) => return Ok(Destination::Occupied),
                _ => {}
            }
            st.held_by_move()
        };
        if self.freezes.held() {
            return Ok(Destination::Frozen);
        }
        if held_by_caller {
            let io = session.lock_io(cover).await;
            settle_removed(&session, io, workspace, None)
                .await
                .map_err(Refused::Failed)?;
        } else {
            self.hold_delete(&[path.to_owned()], held)
                .await?
                .retire_removed(workspace)
                .await
                .map_err(Refused::Failed)?;
        }
        Ok(if session.is_removed() {
            Destination::Ready
        } else {
            Destination::Occupied
        })
    }

    /// Hold the drawings `flagged`, each flagged by a token of the caller's
    /// own ([`Self::prepare_for_move`]), for a delete of their files that
    /// settles them: in the order given, each session's io lock under a share
    /// of `held`. The answer is the hold [`Self::hold_delete`] answers in
    /// every respect: dropped unsettled it takes every flag back and lets
    /// every io lock go, and [`DeleteHold::retire_removed`] settles it. So a
    /// folder's delete, or a file's on another device, keeps each drawing's
    /// flag from before its removal to the settle, the flag going only once
    /// the session's state says where its file went.
    ///
    /// A token whose path `held` does not cover is the error, before any io
    /// lock is taken, with every token dropped and so every flag taken back.
    pub(in crate::path_gate) async fn hold_flagged(
        &self,
        flagged: Vec<Leaving>,
        held: &Lease,
    ) -> Result<DeleteHold, ChanError> {
        let covered: Result<Vec<Lease>, ChanError> = flagged
            .iter()
            .map(|leaving| self.covering(held, leaving.path()))
            .collect();
        let covers = match covered {
            Ok(covers) => covers,
            Err(error) => {
                drop(flagged);
                return Err(error);
            }
        };
        let mut hold = DeleteHold {
            held: Vec::with_capacity(flagged.len()),
        };
        for (leaving, cover) in flagged.into_iter().zip(covers) {
            let io = leaving.session.lock_io(cover).await;
            hold.held.push((leaving, io));
        }
        Ok(hold)
    }

    /// Write the session `leaving` prepared for a move of its file, under the
    /// session's io lock, until it holds no scene its file lacks, and turn the
    /// token's flag into its mark, the session held as removed, in the same
    /// look at its state, under the state lock alone, where the document
    /// registry's
    /// [`write_for_move`](crate::path_gate::doc_sessions::DocRegistry::write_for_move)
    /// holds its record slot too. A push the flag refused stays unsent in its
    /// canvas, which dials again and meets the session once the move settles
    /// it; one taken before the flag is in the file the move takes. The
    /// answer's [`MoveIo`] keeps the io lock to the move's seal, so no
    /// reconcile reads the disk into the session meanwhile, and from the seal
    /// the move's fences refuse one at its admission. A session in a conflict is
    /// not asked to write, as [`Self::flush_path`] says. Any answer but
    /// [`MoveWrite::Marked`] leaves the token's flag as it is, for the token
    /// to take back.
    ///
    /// The mark is set only over the token's own flag: a session whose hold
    /// is anything else by then is the error, with no mark set. Every answer
    /// past the io lock, the mark and the error included, is given once the
    /// record write that follows the rounds has run. A session closed before
    /// the write begins answers [`MoveWrite::Nothing`] before any lock.
    ///
    /// Under `held`, the move's lease, which must cover the session's path
    /// ([`Self::covering`]): a share of it goes with the [`MoveIo`]'s io lock.
    /// One that does not cover the path is the error.
    pub(in crate::path_gate) async fn write_for_move(
        &self,
        leaving: &Leaving,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        held: &Lease,
    ) -> Result<MoveWrite, ChanError> {
        let session = &leaving.session;
        let cover = self.covering(held, &session.path)?;
        if session.closed.load(Ordering::SeqCst) {
            return Ok(MoveWrite::Nothing);
        }
        if session.conflict_baseline().is_some() {
            return Ok(MoveWrite::Unwritten);
        }
        let mut io = session.lock_io(cover).await;
        let mut rounds = 0;
        let written = loop {
            rounds += 1;
            session.lock_state().flush_now = true;
            let durable;
            (durable, io) = flush_session_locked(session, workspace, self_writes, io).await;
            let mut st = session.lock_state();
            if session.closed.load(Ordering::SeqCst)
                || matches!(st.session_state, SessionState::Removed)
            {
                break Ok(MoveWrite::Nothing);
            }
            if durable && !st.session_state.is_dirty() {
                // The token's flag becomes its mark, and nothing else does.
                if !matches!(
                    st.move_state,
                    Some(MoveState::Flagged { owner }) if owner == leaving.owner
                ) {
                    break Err(ChanError::Io("the move does not hold the session".into()));
                }
                let left = st.set_session_state(SessionState::Removed);
                st.move_state = Some(MoveState::Marked {
                    owner: leaving.owner,
                    left,
                });
                break Ok(MoveWrite::Marked(MoveIo { _io: io }));
            }
            // A write that failed, or met a conflict, keeps a scene from the
            // file; elements taken after the write's capture are written in
            // another round, as a close writes them.
            if !durable || rounds == CLOSE_WRITE_ROUNDS {
                break Ok(MoveWrite::Unwritten);
            }
        };
        // Under the move's own lease, which the io guard is held under.
        if let Err(error) = session
            .persist_record_under(workspace, Some(held.share()))
            .await
        {
            tracing::warn!(error = %error, path = %session.path, "persist scene recovery failed");
        }
        written
    }

    /// [`Self::prepare_for_move`] under a move's lease of the test's own on
    /// `path`, let go once the answer is back.
    #[cfg(test)]
    pub(crate) async fn test_prepare_for_move(
        &self,
        path: &str,
    ) -> Result<Option<Leaving>, Refused<ChanError>> {
        let lease = path_gate::top_level(self.gate.admit(
            Op::Move,
            self.gate.test_generation(),
            vec![path.to_owned()],
            None,
        ))
        .await
        .expect("the test's move is admitted");
        self.prepare_for_move(path, &lease)
    }

    /// [`Self::prepare_for_move`], then [`Self::write_for_move`] of its
    /// token, under a move's lease of the test's own on `path`, let go once
    /// the answer is back: a [`MoveIo`] keeps its share. The answer is the
    /// write's, with the token where the write marked the session; a refused
    /// session's token is let go before the answer, and a path with no
    /// session to prepare answers [`MoveWrite::Nothing`] and no token. A
    /// preparation refused busy, or failed, panics.
    #[cfg(test)]
    pub(crate) async fn test_write_for_move(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> (MoveWrite, Option<Leaving>) {
        let lease = path_gate::top_level(self.gate.admit(
            Op::Move,
            self.gate.test_generation(),
            vec![path.to_owned()],
            None,
        ))
        .await
        .expect("the test's move is admitted");
        let leaving = match self.prepare_for_move(path, &lease) {
            Ok(Some(leaving)) => leaving,
            Ok(None) => return (MoveWrite::Nothing, None),
            Err(Refused::Busy | Refused::Held(_)) => {
                panic!("the test's preparation of {path} was busy")
            }
            Err(Refused::Failed(error)) => {
                panic!("the test's preparation of {path} failed: {error}")
            }
        };
        let written = self
            .write_for_move(&leaving, workspace, self_writes, &lease)
            .await
            .expect("the test's write of its own token is no error");
        if matches!(written, MoveWrite::Marked(_)) {
            (written, Some(leaving))
        } else {
            drop(leaving);
            (written, None)
        }
    }

    /// Route one raw watcher event into the affected session, if any.
    /// Every path-bearing event reconciles stat-first, `Removed`
    /// included: the flusher's atomic temp+rename surfaces a watcher
    /// `Removed` for the flushed path on every write, so absence must
    /// be confirmed against the disk (reconcile_session's exists
    /// probe) before a session routes into the removed flow. A rename
    /// reconciles both keys: the vacated source stats absent and lands
    /// in removed, the destination merges as a modify.
    ///
    /// Each reconcile is admitted to its session's path for the work by the
    /// admission's deadline, in the generation `expected`, the one the
    /// reconciler read with `workspace` from the workspace cell
    /// ([`read_cell`]): one not admitted in time, or not in that generation,
    /// keeps its fold owed (`fold_owed`) for the flusher's next tick
    /// ([`Self::reconcile_pending_in`]).
    pub(in crate::path_gate) async fn reconcile_event_in(
        &self,
        workspace: &Arc<Workspace>,
        event: WatchEvent,
        expected: u64,
    ) {
        path_gate::entry(async {
            #[cfg(test)]
            let _pass = self.gate.test_witness().pass(Spawner::SceneReconciler);
            match event.kind {
                WatchKind::Created | WatchKind::Modified | WatchKind::Removed => {
                    if let Some(session) = event.path.as_deref().and_then(|p| self.get(p)) {
                        self.reconcile_live(&session, workspace, Wait::Deadline, expected)
                            .await;
                    }
                }
                WatchKind::Renamed => {
                    if let Some(session) = event.path.as_deref().and_then(|p| self.get(p)) {
                        self.reconcile_live(&session, workspace, Wait::Deadline, expected)
                            .await;
                    }
                    if let Some(session) = event.to.as_deref().and_then(|p| self.get(p)) {
                        self.reconcile_live(&session, workspace, Wait::Deadline, expected)
                            .await;
                    }
                }
                WatchKind::ProviderError => self.reconcile_every(workspace, expected).await,
            }
        })
        .await;
    }

    /// [`Self::reconcile_event_in`] in the gate's generation read at the
    /// call: the reconcile of an event as a test runs it.
    #[cfg(test)]
    pub async fn reconcile_event(&self, workspace: &Arc<Workspace>, event: WatchEvent) {
        self.reconcile_event_in(workspace, event, self.gate.test_generation())
            .await;
    }

    /// Stat-and-reconcile every live session; the answer to a lagged
    /// or unreliable watch stream. Each reconcile is admitted in the
    /// generation `expected`, as [`Self::reconcile_event_in`]'s are.
    pub(in crate::path_gate) async fn reconcile_all_in(
        &self,
        workspace: &Arc<Workspace>,
        expected: u64,
    ) {
        path_gate::entry(self.reconcile_every(workspace, expected)).await;
    }

    /// [`Self::reconcile_all_in`] in the gate's generation read at the call:
    /// the reconcile of every session as a test runs it.
    #[cfg(test)]
    pub async fn reconcile_all(&self, workspace: &Arc<Workspace>) {
        self.reconcile_all_in(workspace, self.gate.test_generation())
            .await;
    }

    async fn reconcile_every(&self, workspace: &Arc<Workspace>, expected: u64) {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::SceneReconciler);
        for session in self.sessions_snapshot() {
            self.reconcile_live(&session, workspace, Wait::Deadline, expected)
                .await;
        }
    }

    /// Re-observe sessions holding an uncorroborated disk observation
    /// (a pending fold or a pending removal), or owing a fold a watcher's
    /// reconcile could not take (`fold_owed`); parity with doc_sessions. Runs
    /// on the flusher tick, and never waits for a path: a busy one keeps what
    /// it owes for the next tick, and so does every one where the gate has
    /// left the generation `expected`, the one the tick read with
    /// `workspace` from the workspace cell ([`read_cell`]).
    pub(in crate::path_gate) async fn reconcile_pending_in(
        &self,
        workspace: &Arc<Workspace>,
        expected: u64,
    ) {
        path_gate::entry(self.reconcile_owed(workspace, expected)).await;
    }

    /// [`Self::reconcile_pending_in`] in the gate's generation read at the
    /// call: the tick's reconcile as a test runs it.
    #[cfg(test)]
    pub async fn reconcile_pending(&self, workspace: &Arc<Workspace>) {
        self.reconcile_pending_in(workspace, self.gate.test_generation())
            .await;
    }

    async fn reconcile_owed(&self, workspace: &Arc<Workspace>, expected: u64) {
        #[cfg(test)]
        let _pass = self.gate.test_witness().pass(Spawner::SceneReconciler);
        for session in self.sessions_snapshot() {
            let pending = {
                let st = session.lock_state();
                st.session_state.has_observation() || st.fold_owed
            };
            if pending {
                self.reconcile_live(&session, workspace, Wait::Never, expected)
                    .await;
            }
        }
    }

    /// Reconcile `session` with its file under its path's admission for the
    /// work in the generation `expected`, made as `wait` says, as the
    /// document registry's reconcile is admitted: one not admitted keeps its
    /// fold owed (`fold_owed`).
    ///
    /// A session a move or a delete holds ([`MoveState`]) is not reconciled
    /// once admitted, a removed one whose file is back included: its fold stays
    /// owed the same way, for a tick once the hold has ended. The move's own
    /// write reconciles a session it flagged where its flush meets a changed
    /// file, through [`flush_session_locked`], which this look does not stand
    /// in.
    async fn reconcile_live(
        &self,
        session: &Arc<SceneSession>,
        workspace: &Arc<Workspace>,
        wait: Wait,
        expected: u64,
    ) {
        let admitted = match wait {
            Wait::Deadline => self
                .gate
                .admit(Op::Reconcile, expected, vec![session.path.clone()], None)
                .await
                .ok(),
            Wait::Never => self.gate.try_admit(Op::Reconcile, expected, &session.path),
        };
        let Some(cover) = admitted else {
            session.lock_state().fold_owed = true;
            return;
        };
        if session.owes_fold_while_held() {
            return;
        }
        reconcile_session_under(session, workspace, cover).await;
    }
}

/// What the load of one drawing record keeps: the session it became, if
/// any, and what the person is told of it: a draft its keep proved, whatever
/// followed, and the conflict its session holds.
#[derive(Default)]
struct LoadedRecovery {
    session: Option<SceneSession>,
    notices: Vec<KeptNotice>,
}

impl LoadedRecovery {
    /// No session, and the notice of a draft the keep proved, if it did.
    fn told(draft: Option<KeptNotice>) -> Self {
        Self {
            session: None,
            notices: draft.into_iter().collect(),
        }
    }
}

/// [`SceneRegistry::load_recoveries_with`] for one path, under its lock, on
/// the blocking pool; the session it builds is the caller's to insert.
fn load_recovery(
    workspace: &Arc<Workspace>,
    path: &str,
    gone: GoneFiles,
    repair: bool,
) -> Result<LoadedRecovery, ChanError> {
    let sweep = || {
        if repair {
            recovery::remove(workspace, RecoveryKind::Scene, path)
        } else {
            sweep_record(workspace, RecoveryKind::Scene, path);
            Ok(())
        }
    };
    let aside = |reason: &str| {
        let aside = recovery::set_aside(workspace, RecoveryKind::Scene, path, reason)?;
        Ok(LoadedRecovery {
            session: None,
            notices: aside
                .into_iter()
                .map(|record| KeptNotice::of(record.notice()))
                .collect(),
        })
    };
    let record = match recovery::read(workspace, RecoveryKind::Scene, path)? {
        recovery::Stored::Record(record) => record,
        recovery::Stored::Skipped => {
            sweep()?;
            return Ok(LoadedRecovery::default());
        }
        recovery::Stored::Missing => return Ok(LoadedRecovery::default()),
        recovery::Stored::Unusable(error) => return aside(&error.to_string()),
        recovery::Stored::Unreadable(error) => return Err(error),
    };
    if matches!(
        record.lifecycle,
        RecoveryState::Clean | RecoveryState::Removed
    ) {
        sweep()?;
        return Ok(LoadedRecovery::default());
    }
    let record = match usable_scene_record(path, record) {
        Ok(record) => record,
        Err(reason) => return aside(&reason),
    };
    // As the document loader: a draft only for a file confirmed missing
    // or whose path runs through a file, and none for a load that leaves
    // such a record where it is. A draft the keep proved is told of
    // whatever follows, also where the load goes on to hold the drawing in
    // conflict with the gone file.
    let mut proven = None;
    if matches!(
        recovery::classify_recorded_file(workspace, path)?,
        WorkspacePath::Missing
    ) {
        if gone == GoneFiles::Leave {
            return Ok(LoadedRecovery::default());
        }
        let told = |draft| proven = Some(KeptNotice::of(draft));
        match recovery::keep_as_draft(workspace, &record, &record.authority.content, told) {
            Ok(_) => return Ok(LoadedRecovery::told(proven)),
            Err(error) if repair => return Err(error),
            Err(error) => tracing::warn!(
                path,
                %error,
                "keeping a recovered drawing as a draft failed; loading it in conflict"
            ),
        }
    }
    let built = scene_seed_read(workspace, path, Some(record), repair).and_then(
        |(disk, unreadable_disk, record)| {
            SceneSession::from_recovery(
                path,
                disk,
                unreadable_disk,
                record.expect("the record was read"),
            )
            .map_err(ChanError::Io)
        },
    );
    let session = match built {
        Ok(session) => session,
        Err(error) if repair => return Err(error),
        Err(error) => {
            tracing::warn!(path, %error, "a scene recovery record does not load; kept");
            return Ok(LoadedRecovery::told(proven));
        }
    };
    let settled = match &session.lock_state().session_state {
        SessionState::Clean => None,
        SessionState::Conflicted(conflict) => Some(Some(conflict.baseline_version)),
        _ => Some(None),
    };
    let Some(conflict_baseline) = settled else {
        sweep()?;
        return Ok(LoadedRecovery::told(proven));
    };
    session
        .detached_at
        .store(now_unix_millis(), Ordering::Relaxed);
    let conflict = conflict_baseline.map(|baseline| KeptNotice {
        notice: RecoveryNotice::Conflict {
            path: path.to_string(),
        },
        conflict_baseline: Some(baseline),
    });
    Ok(LoadedRecovery {
        session: Some(session),
        notices: proven.into_iter().chain(conflict).collect(),
    })
}

/// What a move's write of a session it prepared left
/// ([`SceneRegistry::write_for_move`]). Any answer but [`Self::Marked`]
/// leaves the token's flag as it is.
pub(crate) enum MoveWrite {
    /// The session is closed or already removed: the move takes nothing of
    /// it.
    Nothing,
    /// The session still holds a scene its file lacks: the move must not go
    /// ahead.
    Unwritten,
    /// The session's scene is in its file, and the token's flag is its mark,
    /// the session held as removed until the move settles it: the io lock the
    /// write took, held apart from the token.
    Marked(MoveIo),
}

/// The io lock a move's write of a drawing took
/// ([`SceneRegistry::write_for_move`]), under a share of the move's lease,
/// held to the move's seal so that no reconcile reads the disk into the
/// session meanwhile, and from there the move's fences refuse a reconcile
/// at its admission, as the document registry's
/// [`MoveIo`](crate::path_gate::doc_sessions::MoveIo) is. Dropping it lets the io lock
/// go, then the share; the session stays marked, its mark the token's
/// ([`Leaving`]).
pub(crate) struct MoveIo {
    _io: IoGuard,
}

/// A move's hold on a drawing, from the move's preparation of it
/// ([`SceneRegistry::prepare_for_move`]) until the move settles it once its
/// rename is done or has failed: its flag, which the move's write turns into
/// its mark ([`SceneRegistry::write_for_move`]), as the document registry's
/// [`Leaving`](crate::path_gate::doc_sessions::Leaving) is. Flagged, the session takes
/// no push (refused `moving`) and is otherwise as it was. Marked, it is held
/// as removed, and its canvases are told nothing until the move settles it.
/// The token holds no lock and no share of a lease: a marked session's io
/// lock is the write's [`MoveIo`], and either may go first. Its settle and
/// its drop take the state lock alone and send on unbounded channels, so
/// either may run on any thread, a runtime's or not. A delete's hold of a
/// drawing is such a token too, its flag never turned into a mark, beside
/// the drawing's io lock ([`DeleteHold`]), and so is the flag of a folder's
/// delete, or of a file's on another device, from before its removal
/// ([`SceneRegistry::hold_flagged`]).
///
/// Dropped unsettled (a move refused, a move's job that never ran, or
/// panicked), it takes its hold back: the session is as it was, and the
/// watcher's report of its path settles it as any change on disk.
pub(crate) struct Leaving {
    session: Arc<SceneSession>,
    /// The hold's owner ([`MoveState`]): given by the session to this token
    /// alone.
    owner: u64,
}

impl Leaving {
    /// The path of the session's file.
    pub(crate) fn path(&self) -> &str {
        &self.session.path
    }

    /// The move is done with the file. A flag goes, the session as it was
    /// and its canvases told nothing, whatever `gone` says: a session the move
    /// never marked is not removed by it. A mark goes with the state it
    /// replaced put back, and `gone` says no file is at the session's path
    /// any more: the session stays removed, with no conflict and no record,
    /// and tells its canvases so. Otherwise the file is still there (the
    /// rename failed), and the session is as it was before the mark, its
    /// canvases told nothing.
    pub(crate) fn settle(self, gone: bool) {
        let mut st = self.session.lock_state();
        if self.take_back(&mut st) && gone {
            SceneSession::removed_locked(&mut st);
        }
    }

    /// Whether the session is marked by this token, read under its state
    /// lock.
    pub(crate) fn owns_mark(&self) -> bool {
        matches!(
            self.session.lock_state().move_state,
            Some(MoveState::Marked { owner, .. }) if owner == self.owner
        )
    }

    /// Take this token's hold off the session, under its state lock `st`: a
    /// flag goes, and a mark goes with the state it replaced put back.
    /// Answers whether a mark went. A hold another token set, or none, is
    /// left as it is.
    fn take_back(&self, st: &mut SceneState) -> bool {
        match st.move_state.take_if(|held| held.owner() == self.owner) {
            Some(MoveState::Marked { left, .. }) => {
                st.set_session_state(left);
                true
            }
            Some(MoveState::Flagged { .. }) | None => false,
        }
    }
}

impl Drop for Leaving {
    fn drop(&mut self) {
        let mut st = self.session.lock_state();
        self.take_back(&mut st);
    }
}

/// A delete's hold on the live drawings at or under its path
/// ([`SceneRegistry::hold_delete`], or [`SceneRegistry::hold_flagged`] from
/// flags the delete set before): each one's flag, as a move's preparation
/// sets it, and its io lock under a share of the delete's lease, in the order
/// they were taken. Flagged, a session refuses a canvas's push `moving`, and
/// the flusher's tick, the reaper and a reconcile leave it as they leave one
/// a move holds.
///
/// Dropped unsettled (a delete refused, or one that left the file at its
/// path), it takes every flag back and lets every io lock go: each session is
/// as it was, and its canvases are told nothing. A delete whose file left its
/// path settles it ([`Self::retire_removed`]).
pub(crate) struct DeleteHold {
    held: Vec<(Leaving, IoGuard)>,
}

impl DeleteHold {
    /// Settle each held drawing, in order, once its file has left its path,
    /// as a watcher's proven removal settles one
    /// ([`SceneSession::mark_removed`]). Under its state lock, a session that
    /// holds a scene its file lacks enters the conflict over the removal and
    /// keeps its scene, one already removed stays so and its canvases hear
    /// nothing again, and any other is removed and its canvases hear
    /// `removed`; its flag goes in that same hold of the lock, after the
    /// state, so no push is taken between the two. Then its record is written
    /// or removed for the state it was left in, under its io lock's own share
    /// of the delete's lease and with no state lock held, and then its io lock
    /// goes.
    ///
    /// Every session is settled whatever failed before it. A conflict whose
    /// record did not land is logged and is the answer's error; a removal of
    /// a record that failed is logged and left to the flusher's tick, which
    /// tries it again.
    pub(crate) async fn retire_removed(self, workspace: &Arc<Workspace>) -> Result<(), ChanError> {
        let mut result = Ok(());
        for (leaving, io) in self.held {
            let session = Arc::clone(&leaving.session);
            if let Err(error) = settle_removed(&session, io, workspace, Some(leaving)).await {
                result = Err(error);
            }
        }
        result
    }
}

/// Settle `session`, whose file has left its path, under its io lock `io`,
/// as [`DeleteHold::retire_removed`] says: under its state lock, a session
/// that holds a scene its file lacks enters the conflict over the removal,
/// one already removed stays so, and any other is removed, its canvases told
/// `removed`; `leaving`'s flag, where one is given, goes in that same hold of
/// the lock, after the state, and a flag none is given for is left as it is.
/// Then its record is written or removed for that state under the io lock's
/// share of its lease, and the io lock goes. A conflict whose record did not
/// land is logged and is the error; a removal of a record that failed is
/// logged and left to the flusher's tick.
async fn settle_removed(
    session: &Arc<SceneSession>,
    io: IoGuard,
    workspace: &Arc<Workspace>,
    leaving: Option<Leaving>,
) -> Result<(), ChanError> {
    let conflicted = {
        let mut st = session.lock_state();
        let lacks = st.session_state.is_dirty();
        if lacks {
            SceneSession::enter_conflict_locked(&mut st, content_hash(REMOVED_DISK_MARKER), None);
        } else if !matches!(st.session_state, SessionState::Removed) {
            SceneSession::removed_locked(&mut st);
        }
        if let Some(leaving) = &leaving {
            leaving.take_back(&mut st);
        }
        lacks
    };
    drop(leaving);
    let mut result = Ok(());
    if let Err(error) = session
        .persist_record_under(workspace, Some(io.cover()))
        .await
    {
        if conflicted {
            tracing::warn!(
                path = %session.path,
                %error,
                "the drawing's removal conflict is not recorded"
            );
            result = Err(ChanError::Io(
                "drawing removal conflict is not recorded".into(),
            ));
        } else {
            tracing::warn!(
                path = %session.path,
                %error,
                "the removed drawing's record is left for the flusher's tick"
            );
        }
    }
    drop(io);
    result
}

/// Flush one session to disk: serialize under the lock, CAS-write
/// outside it, commit the token. A CAS conflict means the disk changed
/// under us: reconcile and retry once if authority and disk converge.
/// Other failures keep the session
/// dirty; the content stays safe in memory and in every client, every
/// attachment hears the error from the first failure on, and an attach
/// hears the last one again while failures persist. A conflicted session's
/// flush writes nothing and says so.
///
/// Returns whether the state captured by this call settled durably:
/// true when the write committed, when there was nothing unflushed, or
/// when the CAS-conflict reconcile left authority and disk equal
/// (including the removed-file path, whose authoritative disk state is
/// deliberately "no file"). False means the write failed and the
/// session stays dirty, or an unresolved conflict prevents a flush;
/// the PUT divert turns those into an honest non-200 response.
///
/// The flush runs under `cover`, a lease that covers the session's path,
/// which goes with the io guard into the write's job, and a share of it with
/// the record lock's guard into the record write's job, as a document
/// session's flush runs ([`crate::path_gate::doc_sessions::flush_session_under`]).
pub(in crate::path_gate) async fn flush_session_under(
    session: &Arc<SceneSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
    cover: Lease,
) -> bool {
    let io = session.lock_io(cover).await;
    let (durable, io) = flush_session_locked(session, workspace, self_writes, io).await;
    if let Err(error) = session
        .persist_record_under(workspace, Some(io.cover()))
        .await
    {
        tracing::warn!(error = %error, path = %session.path, "persist scene recovery failed");
    }
    drop(io);
    durable
}

/// [`flush_session_under`] for a test that drives the session outside its
/// registry's gate.
#[cfg(test)]
pub(crate) async fn flush_session(
    session: &Arc<SceneSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
) -> bool {
    let cover = crate::path_gate::doc_sessions::test_cover(&session.path).await;
    flush_session_under(session, workspace, self_writes, cover).await
}

/// How many times a close's write of one session runs while its writes
/// hold and the session still took a newer scene after them.
const CLOSE_WRITE_ROUNDS: usize = 3;

/// With the session's io lock held by the caller, whose guard it takes and
/// answers back: flush the session to `workspace` now, then write or remove
/// its record for the state that leaves, and answer whether that record
/// write held. With no workspace nothing is written, and `recovery_pending`
/// tells whether the last record write held the state. A record write that held while the session still
/// holds a newer scene than it captured runs again, flush and record, up to
/// [`CLOSE_WRITE_ROUNDS`] times, as the document registry's does.
async fn flush_and_record(
    session: &Arc<SceneSession>,
    workspace: Option<&Arc<Workspace>>,
    self_writes: &SelfWrites,
    mut io: IoGuard,
) -> (bool, IoGuard) {
    let Some(workspace) = workspace else {
        return (true, io);
    };
    for _ in 0..CLOSE_WRITE_ROUNDS {
        session.lock_state().flush_now = true;
        io = flush_session_locked(session, workspace, self_writes, io)
            .await
            .1;
        if let Err(error) = session
            .persist_record_under(workspace, Some(io.cover()))
            .await
        {
            tracing::warn!(error = %error, path = %session.path, "persist scene recovery failed");
            return (false, io);
        }
        let st = session.lock_state();
        if !(st.session_state.is_dirty() && st.recovery_pending) {
            break;
        }
    }
    (true, io)
}

/// With the session's io lock held by the caller, whose guard it takes and
/// answers back: flush the session to `workspace` now, and say whether the
/// state it captured settled durably (as [`flush_session`] does).
///
/// The write of the file and what the session takes in from it are one job
/// of the blocking pool, which owns the guard for that job: a caller dropped
/// while the write runs (a cancelled request, a socket task or a flusher
/// aborted at a grace's end) can neither let a reconcile read the file
/// between the write and that bookkeeping, nor leave the session holding the
/// token, baseline and echo of the file the write replaced, which would make
/// its next flush meet its own write as an outside edit and merge against a
/// baseline the file has moved past. Only a job that never ran, or panicked,
/// gives its guard back by losing it, and the guard is then taken again.
async fn flush_session_locked(
    session: &Arc<SceneSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
    mut io: IoGuard,
) -> (bool, IoGuard) {
    for attempt in 0..2u32 {
        let Some(job) = session.begin_flush() else {
            let conflicted = session
                .lock_state()
                .session_state
                .conflict_disk_mtime_ns()
                .is_some();
            if conflicted {
                session.note_flush_failure(CONFLICT_FLUSH_ERROR.to_string());
            }
            return (!conflicted, io);
        };
        #[cfg(test)]
        session.wait_at_write_gate().await;
        // The canonical strict write preflight performs filesystem
        // syscalls, so keep the whole probe off the async runtime.
        // Reserve only after it succeeds; every later failure cancels.
        let ws = Arc::clone(workspace);
        let preflight_path = session.path.clone();
        match tokio::task::spawn_blocking(move || ws.ensure_writable(&preflight_path)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                session.note_flush_failure(e.to_string());
                return (false, io);
            }
            Err(join) => {
                session.note_flush_failure(join.to_string());
                return (false, io);
            }
        }
        let self_write = self_writes.reserve_after_preflight(&session.path);
        let ws = Arc::clone(workspace);
        #[cfg(test)]
        let path = session.path.clone();
        let writer = Arc::clone(session);
        let cover = io.cover();
        #[cfg(test)]
        let version = job.epoch;
        #[cfg(test)]
        let file_write_gate = session
            .file_write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        // `io` moves into the job, which answers it back once the session
        // has taken in what the write left.
        let written = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if writer.fail_after_preflight.swap(false, Ordering::Relaxed) {
                let target = ws.root().join(&path);
                let _ = std::fs::remove_file(&target);
                let _ = std::fs::create_dir(&target);
            }
            let written = match writer.publish_scene(&ws, &job, false) {
                Ok(stat) => {
                    #[cfg(test)]
                    if let Some(gate) = &file_write_gate {
                        gate.hold();
                    }
                    writer.finish_flush(job.epoch, &stat, &job.text);
                    FlushWrite::Written
                }
                Err(chan_workspace::WriteFailure {
                    error: ChanError::WriteConflict { current_mtime_ns },
                    published: chan_workspace::Published::No,
                }) if attempt == 0 => FlushWrite::Conflict { current_mtime_ns },
                Err(failure) => {
                    writer.note_flush_failure(failure.error.to_string());
                    FlushWrite::Failed {
                        committed: matches!(failure.published, chan_workspace::Published::Unknown),
                    }
                }
            };
            #[cfg(test)]
            if let Some(gate) = &file_write_gate {
                gate.landed();
            }
            (written, io)
        })
        .await;
        match written {
            Ok((FlushWrite::Written, io)) => {
                #[cfg(test)]
                if let Some(Origin::Background {
                    spawner: Spawner::SceneFlusher,
                    pass,
                }) = witness::origin()
                {
                    cover.0.gate.test_witness().record(Entry::Settled {
                        pass,
                        path: session.path.clone(),
                        version,
                        generation: cover.generation(),
                    });
                }
                return (true, io);
            }
            Ok((FlushWrite::Failed { committed }, io)) => {
                if !committed {
                    self_writes.cancel(self_write);
                }
                return (false, io);
            }
            Ok((FlushWrite::Conflict { .. }, back)) => {
                io = back;
                self_writes.cancel(self_write);
                // Disk changed since our token: reconcile it, then
                // retry only if the state machine remains flushable.
                // A fold-in deferred for corroboration is not a failure:
                // the pending path owns convergence, so bail without
                // fanning an error.
                reconcile_session_locked(session, workspace).await;
                if session.lock_state().session_state.has_observation() {
                    return (false, io);
                }
            }
            Err(join) => {
                // The job panicked, or a stopping runtime cancelled it
                // before it ran: its guard went with it.
                self_writes.cancel(self_write);
                session.note_flush_failure(join.to_string());
                return (false, session.lock_io(cover).await);
            }
        }
    }
    // Unreachable: attempt 1 exits through an arm above (a second
    // consecutive WriteConflict takes the failure arm).
    (false, io)
}

/// Bring one session in line with the disk: an unchanged token is our
/// own flush echo (ignore); clean parseable content adopts through the
/// replace semantics, while dirty divergence enters the three-way
/// merge gate after corroboration; a vanished file routes into the
/// removed path; a conflicted session's disk side follows the file
/// (`reconcile_conflicted_locked`).
/// Unreadable or unparseable content enters a retained conflict
/// instead of risking authority loss, except in a removed session, which
/// let its scene go with its file and stays removed over a file it cannot
/// read or parse, and in a conflicted one, which takes it in as its disk
/// side once it holds.
///
/// Under `cover`, a lease that covers the session's path, which its io lock
/// is taken under.
pub(in crate::path_gate) async fn reconcile_session_under(
    session: &Arc<SceneSession>,
    workspace: &Arc<Workspace>,
    cover: Lease,
) {
    let io = session.lock_io(cover).await;
    reconcile_session_locked(session, workspace).await;
    if let Err(error) = session
        .persist_record_under(workspace, Some(io.cover()))
        .await
    {
        tracing::warn!(error = %error, path = %session.path, "persist scene recovery failed");
    }
}

/// [`reconcile_session_under`] for a test that drives the session outside
/// its registry's gate.
#[cfg(test)]
pub(crate) async fn reconcile_session(session: &Arc<SceneSession>, workspace: &Arc<Workspace>) {
    let cover = crate::path_gate::doc_sessions::test_cover(&session.path).await;
    reconcile_session_under(session, workspace, cover).await;
}

async fn reconcile_session_locked(session: &Arc<SceneSession>, workspace: &Arc<Workspace>) {
    if session.closed.load(Ordering::Relaxed) {
        return;
    }
    session.lock_state().fold_owed = false;
    let ws = Arc::clone(workspace);
    let path = session.path.clone();
    let disk = match tokio::task::spawn_blocking(move || drawing_disk(&ws, &path)).await {
        Ok(disk) => disk,
        Err(_) => return,
    };
    let (disk_text, disk_stat) = match disk {
        DrawingDisk::Unknown(_) => {
            let mut st = session.lock_state();
            if st.session_state.removal_observation().is_some() {
                st.session_state.clear_observation();
            }
            st.session_state.clear_conflict_observation();
            return;
        }
        DrawingDisk::Gone(_) => {
            let mut st = session.lock_state();
            // Absence must corroborate; parity with doc_sessions.
            if matches!(st.session_state, SessionState::Conflicted(_)) {
                // A conflicted session corroborates absence through its own
                // pending slot (`observe_removal` is a no-op there); once it
                // holds, `mark_removed` refreshes the disk side to the
                // removal marker, as a document session's does.
                let marker = content_hash(REMOVED_DISK_MARKER);
                let observed = st.session_state.conflict_observation();
                let held = matches!(
                    observed,
                    Some((h, m, seen))
                        if h == marker && m.is_none() && seen.elapsed() >= CORROBORATE_AFTER
                );
                let same = matches!(observed, Some((h, m, _)) if h == marker && m.is_none());
                if held {
                    drop(st);
                    session.mark_removed();
                } else if !same {
                    st.session_state.observe_conflict_content(marker, None);
                }
                return;
            }
            match st.session_state.removal_observation() {
                Some(first) if first.elapsed() >= CORROBORATE_AFTER => {
                    drop(st);
                    session.mark_removed();
                }
                Some(_) => {}
                None => st.session_state.observe_removal(),
            }
            return;
        }
        DrawingDisk::Unreadable { stat, hash, error } => {
            let mut st = session.lock_state();
            if matches!(st.session_state, SessionState::Conflicted(_)) {
                reconcile_conflicted_locked(&mut st, &stat, hash);
                return;
            }
            if matches!(st.session_state, SessionState::Removed) {
                return;
            }
            tracing::warn!(
                %error,
                path = %session.path,
                "scene session reconcile read failed; entering conflict"
            );
            SceneSession::enter_conflict_locked(&mut st, hash, stat.mtime_ns);
            return;
        }
        DrawingDisk::Read(text, stat) => (text, stat),
    };
    let hash = content_hash(&disk_text);
    {
        let mut st = session.lock_state();
        if st.session_state.removal_observation().is_some() {
            st.session_state.clear_observation();
        }
        // A conflicted session always reads, ahead of the echo guard below:
        // its token predates the conflict, and the disk side it holds must
        // track the file.
        if matches!(st.session_state, SessionState::Conflicted(_)) {
            reconcile_conflicted_locked(&mut st, &disk_stat, hash);
            return;
        }
        // A matching token settles the event as our own flush echo,
        // except while an observation is pending; parity with
        // doc_sessions. The bytes decide it rather than the token
        // alone, because a filesystem timestamp that did not advance
        // carries an external edit under the token we wrote, and
        // reading that as our own echo is how a hand edit gets
        // swallowed. Checking costs the read this path already makes.
        if disk_stat.mtime_ns.is_some()
            && disk_stat.mtime_ns == st.flushed_mtime_ns
            && st.session_state.content_observation().is_none()
            && st.baseline.verbatim
            && disk_text == st.baseline.content
        {
            return;
        }
        // A file back at a removed session's path is the person's, never an
        // echo; parity with doc_sessions.
        if !matches!(st.session_state, SessionState::Removed) && st.disk_echo.contains(hash) {
            // Our own bytes under a re-stamped mtime or a stale read
            // serving a recent flush back: adopt the token and keep
            // the authority scene. Divergent bytes stay scheduled: if
            // they remain after expiry, they are durable external
            // state and must fold normally.
            st.flushed_mtime_ns = disk_stat.mtime_ns;
            st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
            let disk_matches_authority =
                Scene::parse(&disk_text).is_ok_and(|scene| scene.file_content_eq(&st.scene));
            if disk_matches_authority {
                st.session_state.clear_observation();
            } else if !matches!(
                st.session_state.content_observation(),
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            ) {
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return;
        }
        let disk_matches_authority =
            Scene::parse(&disk_text).is_ok_and(|scene| scene.file_content_eq(&st.scene));
        if disk_matches_authority {
            drop(st);
            session.merge_disk(disk_text, &disk_stat);
            return;
        }
        // A removed session holds no scene of its own: the file back at its
        // path, an empty one included, folds in as it is; parity with
        // doc_sessions. Text that is not a scene is not the let-go scene's
        // either, and a conflict over it would bring that scene back: the
        // session stays removed, as over a file it cannot read.
        if matches!(st.session_state, SessionState::Removed) {
            if scene::validate_merge_input(&disk_text).is_err() {
                return;
            }
            drop(st);
            session.merge_disk(disk_text, &disk_stat);
            return;
        }
        let dirty = st.session_state.is_dirty();
        if disk_text.is_empty() && (dirty || st.disk_echo.any_recent_write()) {
            // The in-flight-upload placeholder guard; parity with
            // doc_sessions, and load-bearing here too: an empty body
            // parses as a valid empty scene, so without this refusal a
            // lying read would tombstone every element. The adopted
            // token lets the next CAS flush restore the scene file.
            st.flushed_mtime_ns = disk_stat.mtime_ns;
            st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
            if !matches!(
                st.session_state.content_observation(),
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            ) {
                tracing::warn!(
                    path = %session.path,
                    "scene session reconcile refused an uncorroborated empty read"
                );
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return;
        }
        if dirty || disk_text.is_empty() {
            // Divergent content into a dirty session (or a stable
            // empty read past the guards above): fold in only after
            // the observation holds unchanged for CORROBORATE_AFTER.
            let observation = st.session_state.content_observation();
            let corroborated = matches!(
                observation,
                Some((pending_hash, pending_mtime, seen))
                    if pending_hash == hash
                        && pending_mtime == disk_stat.mtime_ns
                        && seen.elapsed() >= CORROBORATE_AFTER
            );
            let same_observation = matches!(
                observation,
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            );
            if corroborated {
                drop(st);
                session.merge_disk(disk_text, &disk_stat);
            } else if !same_observation {
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return;
        }
        drop(st);
    }
    // Clean session, non-empty divergent content: an ordinary external
    // edit; fold it in immediately.
    session.merge_disk(disk_text, &disk_stat);
}

/// A conflicted session's reconcile, as a document session's: the scene,
/// the baseline and flushing stay as they are until the person resolves,
/// but the disk side the conflict holds tracks the file, so a reload
/// installs the file's scene as it is and an overwrite names its time. The
/// held bytes at another time take that time at once. Another text is taken
/// once it holds unchanged for `CORROBORATE_AFTER`, as a dirty session's
/// fold is, so a read that lies never swaps the side the person is about to
/// resolve to. Every change of the side tells the pages. Unlike a document's,
/// a drawing's conflict does not end when the file comes to hold one of its
/// sides: only a resolution or a close ends it. `hash` is the hash of the
/// file's text, or of the marker of a file it could not read as text, which
/// is taken in the same way.
fn reconcile_conflicted_locked(st: &mut SceneState, disk_stat: &FileStat, hash: u64) {
    let held = match &st.session_state {
        SessionState::Conflicted(conflict) => conflict.disk_version,
        _ => return,
    };
    if hash == held {
        let SessionState::Conflicted(conflict) = &mut st.session_state else {
            return;
        };
        conflict.pending = None;
        if conflict.disk_mtime_ns != disk_stat.mtime_ns {
            conflict.disk_mtime_ns = disk_stat.mtime_ns;
            let frame = conflict_frame(conflict);
            st.fan(&frame);
        }
        return;
    }
    let observation = st.session_state.conflict_observation();
    let same_observation = matches!(
        observation,
        Some((pending_hash, pending_mtime, _))
            if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
    );
    let corroborated = matches!(
        observation,
        Some((pending_hash, pending_mtime, seen))
            if pending_hash == hash
                && pending_mtime == disk_stat.mtime_ns
                && seen.elapsed() >= CORROBORATE_AFTER
    );
    if !corroborated {
        if !same_observation {
            st.session_state
                .observe_conflict_content(hash, disk_stat.mtime_ns);
        }
        return;
    }
    SceneSession::enter_conflict_locked(st, hash, disk_stat.mtime_ns);
}

/// The background flusher: debounced dirty-session writes, detach
/// flushes, the detach-grace reaper, and the flush-all on shutdown.
/// Spawned once per workspace tenant, through
/// `path_gate::session::spawn_scene_flusher`, next to the doc-session
/// tasks.
///
/// Each tick's passes are admitted in the generation its look into the
/// workspace cell read ([`read_cell`]). A tick that finds the cell held
/// does its flushes, its reconciles and its reaping at a later tick; one
/// that finds it empty only reaps. Told to stop beside a held cell, it
/// looks again every `CELL_RETRY` until the cell can be read, then flushes
/// and closes its sessions as it does beside a free one, in the generation
/// that look read, and says in the log that it is still looking once
/// `STOP_CELL_WARN_AFTER` has passed. The reset or the import that holds
/// the cell flushes and closes the sessions itself only once its first
/// wait has ended with no other owner of the workspace. One whose first
/// wait ends busy flushes and closes them too when it reads the stop
/// signal as it lets the cell go; when the stop lands after that read, the
/// cell is let go with every session as it was and the flusher is the only
/// one left to flush them. Nothing here bounds the looking: the tenant's
/// task owner aborts a flusher that has not ended by the end of its
/// shutdown grace, which is why a route that sees the stop does not leave
/// its sessions to the flusher.
pub(in crate::path_gate) fn spawn_flusher(
    registry: Arc<SceneRegistry>,
    workspace_cell: Arc<crate::path_gate::WorkspaceCellLock>,
    self_writes: Arc<SelfWrites>,
    mut shutdown_rx: watch::Receiver<bool>,
    records_first: Option<Arc<crate::path_gate::collab_sessions::RecordsFirst>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = registry.flush_wake.notified() => {}
                _ = tokio::time::sleep(FLUSH_TICK) => {}
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        let (ws, generation) = read_cell_once_let_go(
                            &workspace_cell,
                            &registry.gate,
                            STOP_CELL_WARN_AFTER,
                            || {
                                tracing::warn!(
                                    sessions = registry.sessions_snapshot().len(),
                                    held_for = ?STOP_CELL_WARN_AFTER,
                                    "workspace cell still held at shutdown; the drawing \
                                     flusher keeps looking and flushes its sessions once the \
                                     cell is let go"
                                );
                            },
                        )
                        .await;
                        // The records of both kinds come before either
                        // kind's files; a flusher with no partner records
                        // its own registry's. Each session's part is
                        // admitted to its path as lifecycle work, in the
                        // generation read with the cell, and the wait for
                        // the partner's records holds no lease.
                        let closed = path_gate::top_level(async {
                            match &records_first {
                                Some(first) => first.take(ws.as_ref(), generation).await,
                                None => {
                                    if let Some(ws) = &ws {
                                        registry.record_all_in(ws, generation).await;
                                    }
                                }
                            }
                            registry
                                .close_all_at_shutdown_in(
                                    ws.as_ref(),
                                    &self_writes,
                                    records_first
                                        .as_ref()
                                        .map_or(StopKind::Exit, |first| first.stop_kind()),
                                    generation,
                                )
                                .await
                        })
                        .await;
                        if !closed.lost.is_empty() {
                            tracing::warn!(
                                lost = ?closed.lost,
                                "at shutdown, drawing text reached neither its file nor a \
                                 recovery copy; its pages were told it is lost on the server"
                            );
                        }
                        return;
                    }
                }
            }
            path_gate::top_level(async {
                match read_cell(&workspace_cell, &registry.gate) {
                    CellRead::Workspace(ws, generation) => {
                        registry.flush_pass_in(&ws, &self_writes, generation).await;
                        registry.reconcile_pending_in(&ws, generation).await;
                        registry.reap_pass_in(generation);
                    }
                    CellRead::Empty(generation) => registry.reap_pass_in(generation),
                    // No generation was read with the cell, so nothing is
                    // admitted: a held cell reaps nothing either.
                    CellRead::Held => {}
                }
            })
            .await;
        }
    })
}

/// The reconciler: subscribes the RAW watcher feed (pre-suppression;
/// sessions do their own precise mtime-token echo filtering instead of
/// the coarse SelfWrites window) and folds external writes into live
/// sessions. A lagged receiver or provider error reconciles everything.
///
/// So does an event that met a held workspace cell: the reconciler looks
/// again every `CELL_RETRY` and reconciles every session once the cell
/// can be read, so no event's effect is lost to the hold. Each reconcile is
/// admitted in the generation its look into the cell read ([`read_cell`]).
pub(in crate::path_gate) fn spawn_reconciler(
    registry: Arc<SceneRegistry>,
    workspace_cell: Arc<crate::path_gate::WorkspaceCellLock>,
    mut events: broadcast::Receiver<WatchEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // An event arrived whose effect is not applied yet: the receiver
        // lagged, or the cell was held when the event was taken.
        let mut owes_all = false;
        loop {
            let event = tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                    continue;
                }
                received = events.recv() => match received {
                    Ok(event) => Some(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        owes_all = true;
                        None
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                () = tokio::time::sleep(CELL_RETRY), if owes_all => None,
            };
            match read_cell(&workspace_cell, &registry.gate) {
                CellRead::Held => owes_all = true,
                // The route that left the cell empty closed every session.
                CellRead::Empty(_) => owes_all = false,
                CellRead::Workspace(ws, generation) => {
                    if owes_all {
                        owes_all = false;
                        path_gate::top_level(registry.reconcile_all_in(&ws, generation)).await;
                    } else if let Some(event) = event {
                        path_gate::top_level(registry.reconcile_event_in(&ws, event, generation))
                            .await;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
pub(crate) async fn characterization_http_trace(
) -> crate::path_gate::collab_sessions::characterization::HttpTrace {
    use crate::path_gate::collab_sessions::characterization::{
        HttpOutcomeTrace, HttpTrace, HttpViewTrace,
    };

    fn outcome(outcome: HttpReplaceOutcome, expected_token: Option<i64>) -> HttpOutcomeTrace {
        match outcome {
            HttpReplaceOutcome::Applied { .. }
            | HttpReplaceOutcome::FileAtPath { .. }
            | HttpReplaceOutcome::Frozen
            | HttpReplaceOutcome::Closed
            | HttpReplaceOutcome::Removed => {
                panic!("characterization expected a refusal of the write's own")
            }
            HttpReplaceOutcome::PreconditionRequired {
                current_version,
                disk_mtime_ns,
            } => HttpOutcomeTrace::PreconditionRequired {
                current_version,
                token_matches: disk_mtime_ns == expected_token,
            },
            HttpReplaceOutcome::Stale {
                current_version,
                disk_mtime_ns,
            } => HttpOutcomeTrace::Stale {
                current_version,
                token_matches: disk_mtime_ns == expected_token,
            },
            HttpReplaceOutcome::Conflicted { disk_mtime_ns, .. } => HttpOutcomeTrace::Conflicted {
                token_matches: disk_mtime_ns == expected_token,
            },
        }
    }

    fn view(session: &SceneSession, expected_conflict_token: Option<Option<i64>>) -> HttpViewTrace {
        let read = session.http_read_view();
        let write = session.http_write_view();
        HttpViewTrace {
            authority_version: read.authority_version,
            read_write_version_match: read.authority_version == write.authority_version,
            read_write_token_match: read.disk_mtime_ns == write.disk_mtime_ns,
            disk_conflicted: read.disk_conflicted,
            conflict_layer_present: write.conflict_mtime_ns.is_some(),
            conflict_token_matches: write.conflict_mtime_ns == expected_conflict_token,
        }
    }

    fn body(ids: &[&str]) -> String {
        let elements: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                serde_json::json!({
                    "id": id,
                    "type": "rectangle",
                    "version": 1,
                    "versionNonce": index as u64 + 1,
                    "index": format!("a{index}"),
                    "isDeleted": false,
                })
            })
            .collect();
        serde_json::json!({
            "type": "excalidraw",
            "version": 2,
            "source": "test",
            "elements": elements,
            "appState": {},
            "files": {},
        })
        .to_string()
    }

    let config = tempfile::tempdir().expect("config tempdir");
    let root = tempfile::tempdir().expect("workspace tempdir");
    let library =
        chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
    library
        .register_workspace(root.path())
        .expect("register workspace");
    let workspace = library.open_workspace(root.path()).expect("workspace");
    let initial = body(&["base"]);
    workspace
        .write_text("b.excalidraw", &initial)
        .expect("seed");
    let stat = workspace.stat("b.excalidraw").expect("seed stat");
    let scene = Scene::parse(&initial).expect("seed scene");
    let session = Arc::new(SceneSession::new("b.excalidraw", &initial, scene, &stat));
    let initial_token = session.http_write_view().disk_mtime_ns;
    let local = body(&["base", "local"]);

    let precondition_required = outcome(
        session
            .apply_http_replace(&local, WritePreconditions::default(), &Freezes::default())
            .expect("precondition outcome"),
        initial_token,
    );
    let stale = outcome(
        session
            .apply_http_replace(
                &local,
                WritePreconditions {
                    expected_mtime_ns: initial_token,
                    authority_version: Some(99),
                    ..WritePreconditions::default()
                },
                &Freezes::default(),
            )
            .expect("stale outcome"),
        initial_token,
    );

    let disk = body(&["disk"]);
    workspace
        .write_text("b.excalidraw", &disk)
        .expect("disk side");
    let disk_stat = workspace.stat("b.excalidraw").expect("disk stat");
    session.test_force_conflict(disk.clone(), &disk_stat);
    let conflicted = outcome(
        session
            .apply_http_replace(&local, WritePreconditions::default(), &Freezes::default())
            .expect("conflict outcome"),
        disk_stat.mtime_ns,
    );
    let conflicted_view = view(&session, Some(disk_stat.mtime_ns));

    assert_eq!(
        session
            .reload_conflict(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await,
        Resolution::Resolved
    );
    let reloaded_view = view(&session, None);

    let local = body(&["disk", "local"]);
    session.apply_replace(&local).expect("local replacement");
    let second_disk = body(&["disk", "external"]);
    workspace
        .write_text("b.excalidraw", &second_disk)
        .expect("second disk side");
    let second_disk_stat = workspace.stat("b.excalidraw").expect("second disk stat");
    session.test_force_conflict(second_disk, &second_disk_stat);
    assert_eq!(
        session
            .overwrite_conflict(
                &workspace,
                &SelfWrites::new(),
                &Freezes::default(),
                &ChosenOver::UNNAMED
            )
            .await,
        Resolution::Resolved
    );
    let overwritten_view = view(&session, None);

    HttpTrace {
        precondition_required,
        stale,
        conflicted,
        conflicted_view,
        reloaded_view,
        overwritten_view,
    }
}

#[cfg(test)]
mod tests {
    mod board_moves;

    use super::*;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    struct Fixture {
        _cfg: TempDir,
        root: TempDir,
        workspace: Arc<Workspace>,
        registry: Arc<SceneRegistry>,
        self_writes: SelfWrites,
    }

    fn fixture(files: &[(&str, &str)]) -> Fixture {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for (path, content) in files {
            workspace.write_text(path, content).unwrap();
        }
        Fixture {
            _cfg: cfg,
            root,
            workspace,
            registry: Arc::new(SceneRegistry::new()),
            self_writes: SelfWrites::new(),
        }
    }

    impl Fixture {
        /// Stage an edit made by something other than this session.
        ///
        /// Writing the bytes is not enough to stage one. Two atomic
        /// writes to a path can land on the same `mtime_ns`, and an
        /// unchanged token is exactly how a session recognises its own
        /// flush echo: the CAS write commits instead of conflicting
        /// (`write_text_if_unchanged`) and the reconcile returns
        /// without folding anything in (the flush-echo guard). Both
        /// read a stale token as "the disk did not move", so a test
        /// that only writes is asserting against a divergence the
        /// session never sees. Moving the token deliberately makes the
        /// divergence the test's own input rather than a property of
        /// the filesystem clock.
        /// Stage an external edit that lands inside the window the
        /// session's token names: the bytes move, the timestamp does
        /// not. That is the collision the CAS and the echo guard both
        /// have to survive, staged deliberately rather than waited for.
        fn external_write_keeping_mtime(&self, path: &str, content: &str, mtime_ns: i64) {
            self.workspace.write_text(path, content).unwrap();
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(self.root.path().join(path))
                .unwrap();
            let stamp = UNIX_EPOCH + Duration::from_nanos(mtime_ns as u64);
            file.set_times(std::fs::FileTimes::new().set_modified(stamp))
                .unwrap();
        }

        fn external_write(&self, path: &str, content: &str) {
            self.workspace.write_text(path, content).unwrap();
            self.advance_mtime(path);
        }

        /// Move `path`'s mtime strictly forward. Relative to the
        /// current value, so it outruns whatever the write stamped
        /// without depending on the clock having advanced at all.
        fn advance_mtime(&self, path: &str) {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(self.root.path().join(path))
                .unwrap();
            let advanced = file.metadata().unwrap().modified().unwrap() + Duration::from_secs(1);
            file.set_times(std::fs::FileTimes::new().set_modified(advanced))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn incompatible_recovered_scene_falls_back_to_fresh_disk_open() {
        let disk = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &disk)]);
        let invalid = "{not a scene}";
        let record = RecoveryRecord::new(
            RecoveryKind::Scene,
            "b.excalidraw".into(),
            RecoveryAuthority {
                content: invalid.into(),
                version: 2,
                write_budget: 1024,
                flushed_mtime_ns: None,
            },
            RecoveryBaseline {
                content: invalid.into(),
                content_hash: content_hash(invalid),
                mtime_ns: None,
                authority_version: 1,
            },
            RecoveryState::Dirty,
        );
        recovery::store(&fx.workspace, &record).unwrap();

        let handle = fx
            .registry
            .attach(&fx.workspace, "b.excalidraw", "w1")
            .await
            .expect("invalid recovery is absent when fresh disk is usable");
        assert_eq!(
            handle.session().authority_view().0,
            Scene::parse(&disk).unwrap().serialize_file()
        );
    }

    #[tokio::test]
    async fn unsaved_scene_authority_is_recorded_in_the_workspaces_sidecar() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        let record = fx
            .workspace
            .paths()
            .root
            .join("editor-sessions/v1/scenes/b.excalidraw.json");
        assert!(
            record.is_file(),
            "the drawing's recovery record is not in the workspace's sidecar directory"
        );
        let record: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        let authority = Scene::parse(record["authority"].as_str().unwrap()).unwrap();
        assert!(authority.element("x").is_some());
    }

    #[tokio::test]
    async fn recording_unsaved_scene_authority_writes_no_chan_entry_into_the_workspace() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        assert!(
            !fx.root.path().join(".chan").exists(),
            "recording a drawing's unsaved authority wrote a .chan entry into the workspace"
        );
    }

    /// A record an earlier version left in the workspace's own tree is not
    /// read: a session opened beside it starts from the file on disk.
    #[tokio::test]
    async fn a_scene_record_left_in_the_workspace_tree_offers_no_recovery() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        let left = handle
            .session()
            .record_capture()
            .expect("a dirty session has a record");
        let old_place = fx
            .root
            .path()
            .join(".chan/editor-sessions/v1/scenes/b.excalidraw.json");
        std::fs::create_dir_all(old_place.parent().unwrap()).unwrap();
        std::fs::write(&old_place, serde_json::to_vec(&left).unwrap()).unwrap();

        let restarted = Arc::new(SceneRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "b.excalidraw", "w2")
            .await
            .expect("attach beside the left record");
        let authority = Scene::parse(&reopened.session().authority_view().0).unwrap();
        assert!(
            authority.element("x").is_none(),
            "a recovery record left in the workspace tree was offered"
        );
        assert!(old_place.is_file(), "the old record was deleted");
        assert!(
            !fx.workspace
                .paths()
                .editor_sessions
                .join("v1/scenes/b.excalidraw.json")
                .exists(),
            "the old record was migrated into the sidecar"
        );
    }

    fn elem(id: &str, version: u64, nonce: u64, index: &str) -> Value {
        json!({
            "id": id,
            "type": "rectangle",
            "version": version,
            "versionNonce": nonce,
            "index": index,
            "isDeleted": false,
        })
    }

    fn body(elements: Value) -> String {
        json!({
            "type": "excalidraw",
            "version": 2,
            "source": "test",
            "elements": elements,
            "appState": {},
            "files": {},
        })
        .to_string()
    }

    async fn attach(
        fx: &Fixture,
        path: &str,
        window: &str,
    ) -> (SceneAttachHandle, mpsc::UnboundedReceiver<String>) {
        let mut handle = fx
            .registry
            .attach(&fx.workspace, path, window)
            .await
            .expect("attach");
        let frames = handle.take_frames();
        (handle, frames)
    }

    /// Drain everything currently enqueued. All enqueues under test
    /// happen synchronously before this runs, so nothing is racy.
    fn drain(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(s) = rx.try_recv() {
            out.push(serde_json::from_str(&s).unwrap());
        }
        out
    }

    fn types(frames: &[Value]) -> Vec<&str> {
        frames.iter().map(|v| v["type"].as_str().unwrap()).collect()
    }

    fn backdate_dirty(session: &Arc<SceneSession>) {
        let mut st = session.lock_state();
        st.session_state = SessionState::Dirty {
            since: Instant::now()
                .checked_sub(SCENE_FLUSH_DEBOUNCE + Duration::from_millis(50))
                .unwrap(),
        };
    }

    /// Age the pending disk observation past CORROBORATE_AFTER so the
    /// next reconcile treats it as corroborated.
    fn backdate_pending_fold(session: &Arc<SceneSession>) {
        let mut st = session.lock_state();
        let pending = st
            .session_state
            .content_observation_mut()
            .expect("a pending fold to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    /// Age the pending absence past CORROBORATE_AFTER so the next
    /// reconcile confirms the removal.
    fn backdate_pending_removal(session: &Arc<SceneSession>) {
        session.test_backdate_pending_removal();
    }

    #[tokio::test]
    async fn attach_snapshots_and_seeds_from_disk() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 3, 7, "a1")])))]);
        let (_h, mut rx) = attach(&fx, "b.excalidraw", "win-1").await;
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        let snap = &frames[0];
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["path"], "b.excalidraw");
        assert_eq!(snap["version"], 0);
        assert_eq!(snap["elements"][0]["id"], "x");
        assert_eq!(snap["appState"], json!({}));
        assert_eq!(snap["files"], json!({}));
        assert_eq!(snap["dirty"], false);
        assert!(snap["mtime_ns"].is_string());
        assert_eq!(snap["cursors"], json!([]));
    }

    #[tokio::test]
    async fn attach_snapshot_restores_missing_and_zero_element_versions() {
        let disk = body(json!([
            { "id": "missing", "type": "rectangle" },
            { "id": "zero", "type": "rectangle", "version": 0 }
        ]));
        let fx = fixture(&[("b.excalidraw", &disk)]);
        let (_handle, mut rx) = attach(&fx, "b.excalidraw", "win-1").await;
        let snapshot = drain(&mut rx).remove(0);
        let elements = snapshot["elements"].as_array().unwrap();

        for id in ["missing", "zero"] {
            let element = elements
                .iter()
                .find(|element| element["id"].as_str() == Some(id))
                .unwrap();
            assert_eq!(element["version"], 1, "{id} is sent at version 1");
        }
        assert_eq!(snapshot["dirty"], false);
    }

    #[tokio::test]
    async fn merged_outcome_preserves_durable_baseline_through_observation() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        ha.push(vec![elem("y", 1, 2, "a2")], None, None).unwrap();
        drain(&mut rx);

        let disk = body(json!([elem("x", 1, 1, "a1"), elem("z", 1, 3, "a3")]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        let merged = body(json!([
            elem("x", 1, 1, "a1"),
            elem("y", 1, 2, "a2"),
            elem("z", 1, 3, "a3")
        ]));
        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Merged(merged));

        let authority = Scene::parse(&ha.session().authority_view().0).unwrap();
        assert!(authority.element("y").is_some());
        assert!(authority.element("z").is_some());
        let expected_baseline = Scene::parse(&disk).unwrap().serialize_file();
        let mut st = ha.session().lock_state();
        assert!(matches!(st.session_state, SessionState::Dirty { .. }));
        assert_eq!(st.baseline.content, expected_baseline);
        assert_eq!(st.baseline.content_hash, content_hash(&expected_baseline));
        assert_eq!(st.baseline.mtime_ns, stat.mtime_ns);
        assert_eq!(st.baseline.authority_version, st.version);

        let baseline = (
            st.baseline.content.clone(),
            st.baseline.content_hash,
            st.baseline.mtime_ns,
            st.baseline.authority_version,
        );
        st.session_state
            .observe_content(content_hash("next disk"), Some(99));
        assert!(matches!(
            st.session_state,
            SessionState::Observing {
                dirty_since: Some(_),
                ..
            }
        ));
        assert_eq!(
            baseline,
            (
                st.baseline.content.clone(),
                st.baseline.content_hash,
                st.baseline.mtime_ns,
                st.baseline.authority_version,
            ),
            "an observation cannot mutate the durable baseline"
        );
    }

    #[tokio::test]
    async fn conflict_retains_three_versions_and_pauses_flush() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        ha.push(vec![elem("x", 2, 2, "a1")], None, None).unwrap();
        drain(&mut rx);

        let disk = body(json!([elem("x", 2, 3, "a1")]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Conflict);

        let first_id = {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("overlap must enter Conflicted");
            };
            assert_eq!(conflict.baseline_version, st.baseline.content_hash);
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_mtime_ns, stat.mtime_ns);
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(
                st.baseline.content,
                Scene::parse(&seed).unwrap().serialize_file()
            );
            assert_eq!(st.baseline.mtime_ns, st.flushed_mtime_ns);
            assert_eq!(st.baseline.authority_version, 0);
            conflict.id.clone()
        };

        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Conflict);
        ha.push(vec![elem("y", 1, 4, "a2")], None, None).unwrap();
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("collaboration must remain conflicted");
            };
            assert_eq!(conflict.id, first_id, "conflict id must stay stable");
            assert_eq!(conflict.authority_version, st.version);
        }
        assert!(
            ha.session().begin_flush().is_none(),
            "automatic flush pauses in Conflicted"
        );
        assert!(
            !flush_session(ha.session(), &fx.workspace, &fx.self_writes).await,
            "a forced flush must not report a conflict as durable"
        );
    }

    #[tokio::test]
    async fn disk_equal_to_dirty_authority_advances_baseline_and_cleans() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        ha.push(vec![elem("x", 1, 1, "a1")], None, None).unwrap();
        drain(&mut rx);

        let authority = ha.session().authority_view().0;
        fx.external_write("b.excalidraw", &authority);
        ha.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert!(matches!(st.session_state, SessionState::Clean));
        assert_eq!(st.baseline.content, authority);
        assert_eq!(st.baseline.content_hash, content_hash(&authority));
        assert_eq!(st.baseline.mtime_ns, st.flushed_mtime_ns);
        assert_eq!(st.baseline.authority_version, st.version);
    }

    #[tokio::test]
    async fn distinct_external_element_merges_flushes_and_broadcasts_once() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        ha.push(vec![elem("y", 1, 2, "a2")], None, None).unwrap();
        drain(&mut rx);

        let disk = body(json!([elem("x", 1, 1, "a1"), elem("z", 1, 3, "a3")]));
        fx.external_write("b.excalidraw", &disk);
        ha.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let authority = Scene::parse(&ha.session().authority_view().0).unwrap();
        for id in ["x", "y", "z"] {
            assert!(authority.element(id).is_some(), "merged element {id}");
        }
        let updates = drain(&mut rx);
        assert_eq!(types(&updates), ["update"], "merged authority fans once");

        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let disk = Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap()).unwrap();
        for id in ["x", "y", "z"] {
            assert!(disk.element(id).is_some(), "flushed element {id}");
        }
        let flushed = drain(&mut rx);
        assert_eq!(types(&flushed), ["flush"], "merged authority flushes once");
        assert_eq!(flushed[0]["dirty"], false);
    }

    #[tokio::test]
    async fn same_element_edit_conflicts_and_reload_adopts_disk() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let seed = body(json!([baseline_element]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);

        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        ha.push(vec![local_element], None, None).unwrap();
        drain(&mut rx);
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().merge_disk(disk.clone(), &stat);

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("same-field element edits must conflict");
            };
            assert_eq!(st.scene.element("x").unwrap().value["x"], 20);
            assert_eq!(conflict.baseline_version, st.baseline.content_hash);
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_version, content_hash(&disk));
        }
        assert!(drain(&mut rx).is_empty(), "conflict has no silent winner");

        assert_eq!(
            ha.session()
                .reload_conflict(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(
            Scene::parse(&ha.session().authority_view().0)
                .unwrap()
                .element("x")
                .unwrap()
                .value["x"],
            30
        );
        let reloaded = drain(&mut rx);
        assert_eq!(types(&reloaded), ["update", "flush"]);
        assert_eq!(
            reloaded[1],
            json!({
                "type": "flush",
                "dirty": false,
                "mtime_ns": stat.mtime_ns.expect("the file's time").to_string(),
                "size": stat.size,
            }),
            "the reload leaves the session clean at the disk's time and size"
        );
    }

    #[tokio::test]
    async fn conflicted_snapshot_marks_the_conflict_for_fresh_attaches() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let seed = body(json!([baseline_element]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        let clean = drain(&mut rx);
        assert_eq!(types(&clean), ["snapshot"]);

        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        ha.push(vec![local_element], None, None).unwrap();
        drain(&mut rx);
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().merge_disk(disk, &stat);
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Conflicted(_)
        ));

        let (_hb, mut rx2) = attach(&fx, "b.excalidraw", "w2").await;
        let frames = drain(&mut rx2);
        assert_eq!(types(&frames), ["snapshot"]);
        assert_eq!(frames[0]["elements"][0]["x"], 20);
        assert_eq!(frames[0]["conflicted"], true);
        assert_eq!(frames[0]["dirty"], true);
        assert_eq!(clean[0]["conflicted"], false);
        assert_eq!(clean[0]["dirty"], false);
    }

    #[tokio::test]
    async fn overwrite_scene_conflict_flushes_authority_and_rebroadcasts() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let seed = body(json!([baseline_element]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);

        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        ha.push(vec![local_element], None, None).unwrap();
        drain(&mut rx);
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().merge_disk(disk, &stat);

        assert_eq!(
            ha.session()
                .overwrite_conflict(
                    &fx.workspace,
                    &fx.self_writes,
                    &Freezes::default(),
                    &ChosenOver::UNNAMED
                )
                .await,
            Resolution::Resolved
        );
        assert_eq!(
            Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap())
                .unwrap()
                .element("x")
                .unwrap()
                .value["x"],
            20
        );
        let frames = drain(&mut rx);
        assert_eq!(types(&frames), ["flush", "snapshot"]);
        assert_eq!(frames[1]["elements"][0]["x"], 20);
    }

    #[tokio::test]
    async fn conflicted_scene_rehydrates_after_server_restart_without_flushing_authority() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let seed = body(json!([baseline_element]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);

        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        handle
            .push(vec![local_element], None, None)
            .expect("local edit");
        drain(&mut frames);
        let authority = handle.session().authority_view().0;

        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        let restarted = Arc::new(SceneRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "b.excalidraw", "w2")
            .await
            .expect("restart attach");
        let view = reopened.session().http_read_view();
        assert!(
            Scene::parse(&view.content)
                .unwrap()
                .file_content_eq(&Scene::parse(&authority).unwrap()),
            "live scene authority rehydrates"
        );
        assert!(view.disk_conflicted, "scene conflict survives restart");
        {
            let state = reopened.session().lock_state();
            let durable = Scene::parse(&state.baseline.content).unwrap();
            assert!(durable.file_content_eq(&Scene::parse(&seed).unwrap()));
            let SessionState::Conflicted(conflict) = &state.session_state else {
                panic!("reopened scene must remain conflicted");
            };
            assert_eq!(conflict.baseline_version, state.baseline.content_hash);
            assert_eq!(conflict.authority_version, state.version);
        }

        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap())
                .unwrap()
                .file_content_eq(&Scene::parse(&disk).unwrap()),
            "restart must not flush stale scene authority over retained disk"
        );
    }

    #[tokio::test]
    async fn conflicted_scene_rehydration_collapses_when_disk_matches_authority() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let seed = body(json!([baseline_element]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);

        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        handle
            .push(vec![local_element], None, None)
            .expect("local edit");
        drain(&mut frames);
        let authority = handle.session().authority_view().0;

        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        fx.external_write("b.excalidraw", &authority);
        let restarted = Arc::new(SceneRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "b.excalidraw", "w2")
            .await
            .expect("restart attach");
        assert!(
            !reopened.session().http_read_view().disk_conflicted,
            "a resolved scene conflict must not re-prompt"
        );
        {
            let state = reopened.session().lock_state();
            assert!(matches!(state.session_state, SessionState::Clean));
            assert!(state
                .scene
                .file_content_eq(&Scene::parse(&authority).unwrap()));
            assert!(Scene::parse(&state.baseline.content)
                .unwrap()
                .file_content_eq(&Scene::parse(&authority).unwrap()));
        }

        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap())
                .unwrap()
                .file_content_eq(&Scene::parse(&authority).unwrap())
        );
    }

    #[tokio::test]
    async fn conflicted_scene_rehydration_collapses_when_disk_matches_baseline() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let seed = body(json!([baseline_element]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);

        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        handle
            .push(vec![local_element], None, None)
            .expect("local edit");
        drain(&mut frames);
        let authority = handle.session().authority_view().0;

        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        fx.external_write("b.excalidraw", &seed);
        let restarted = Arc::new(SceneRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "b.excalidraw", "w2")
            .await
            .expect("restart attach");
        assert!(
            !reopened.session().http_read_view().disk_conflicted,
            "a baseline-restored scene conflict must not re-prompt"
        );
        {
            let state = reopened.session().lock_state();
            assert!(matches!(state.session_state, SessionState::Dirty { .. }));
            assert!(state
                .scene
                .file_content_eq(&Scene::parse(&authority).unwrap()));
            assert!(Scene::parse(&state.baseline.content)
                .unwrap()
                .file_content_eq(&Scene::parse(&seed).unwrap()));
        }

        backdate_dirty(reopened.session());
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap())
                .unwrap()
                .file_content_eq(&Scene::parse(&authority).unwrap())
        );
    }

    #[tokio::test]
    async fn delete_while_dirty_enters_conflicted() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        ha.push(vec![elem("y", 1, 2, "a2")], None, None).unwrap();
        drain(&mut rx);
        let authority = ha.session().authority_view().0;

        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("delete versus edit must enter Conflicted");
            };
            assert!(st.scene.element("y").is_some(), "local authority retained");
            assert_eq!(
                st.baseline.content,
                Scene::parse(&seed).unwrap().serialize_file()
            );
            assert_eq!(conflict.baseline_version, st.baseline.content_hash);
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_mtime_ns, None);
        }
        assert_eq!(drain(&mut rx).len(), 0, "neither side wins");
        drop(ha);

        let restarted = Arc::new(SceneRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "b.excalidraw", "w2")
            .await
            .expect("removed-side scene conflict rehydrates");
        let view = reopened.session().http_read_view();
        assert!(view.disk_conflicted);
        assert!(Scene::parse(&view.content)
            .unwrap()
            .file_content_eq(&Scene::parse(&authority).unwrap()));
        {
            let st = reopened.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("removed-side scene conflict must survive restart");
            };
            assert_eq!(conflict.disk_version, content_hash(REMOVED_DISK_MARKER));
        }
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(!fx.root.path().join("b.excalidraw").exists());
    }

    #[tokio::test]
    async fn oversized_drawing_is_unreadable_across_session_reads() {
        use chan_workspace::read_counts::{side_bytes, whole_reads};

        let path = "b.excalidraw";
        let fx = fixture(&[(path, &body(json!([])))]);
        let (handle, _frames) = attach(&fx, path, "w1").await;
        let session = handle.session();
        let file = fx.workspace.root().join(path);
        std::fs::File::create(&file)
            .unwrap()
            .set_len(chan_workspace::workspace::RECOVERY_RECORD_LIMIT + 1)
            .unwrap();
        let reads = || (whole_reads(&file), side_bytes(&file));
        let before = reads();
        let stat = fx.workspace.stat(path).unwrap();

        assert!(scene_seed_read(&fx.workspace, path, None, false).is_err());
        reconcile_session(session, &fx.workspace).await;
        let (record, marker) = {
            let st = session.lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("an oversized drawing must conflict");
            };
            assert_eq!(conflict.disk_mtime_ns, stat.mtime_ns);
            (session.record_for(&st).unwrap(), conflict.disk_version)
        };
        let (disk, unreadable, _) =
            scene_seed_read(&fx.workspace, path, Some(record), true).unwrap();
        assert!(disk.is_none());
        assert_eq!(unreadable, Some((marker, stat.mtime_ns)));

        let reload = session
            .reload_conflict(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await;
        assert_eq!(reload, Resolution::Failed);
        assert!(session.http_read_view().disk_conflicted);
        let found = look_at_disk(&fx.workspace, path, content_hash)
            .await
            .unwrap();
        assert!(found.text.is_none());
        assert_eq!((found.hash, found.mtime_ns), (marker, stat.mtime_ns));
        assert_eq!(reads(), before);
    }

    #[tokio::test]
    async fn invalid_external_replacement_enters_conflicted() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        fx.external_write("b.excalidraw", "{oops");
        ha.session().lock_state().flushed_mtime_ns = None;

        reconcile_session(ha.session(), &fx.workspace).await;

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("invalid replacement must conflict");
            };
            assert!(st.scene.element("x").is_some());
            assert_eq!(
                st.baseline.content,
                Scene::parse(&seed).unwrap().serialize_file()
            );
            assert_eq!(conflict.disk_version, content_hash("{oops"));
            assert_eq!(conflict.disk_version, content_hash("{oops"));
        }
        assert!(drain(&mut rx).is_empty());
        drop(ha);

        let restarted = Arc::new(SceneRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "b.excalidraw", "w2")
            .await
            .expect("invalid-side scene conflict rehydrates");
        let view = reopened.session().http_read_view();
        assert!(view.disk_conflicted);
        assert!(Scene::parse(&view.content)
            .unwrap()
            .file_content_eq(&Scene::parse(&seed).unwrap()));
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("b.excalidraw").unwrap(), "{oops");
    }

    #[tokio::test]
    async fn empty_file_seeds_an_empty_scene() {
        let fx = fixture(&[("b.excalidraw", "")]);
        let (_h, mut rx) = attach(&fx, "b.excalidraw", "win-1").await;
        let frames = drain(&mut rx);
        assert_eq!(frames[0]["elements"], json!([]));
    }

    #[tokio::test]
    async fn concurrent_first_attaches_share_one_session() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (a, b) = tokio::join!(
            fx.registry.attach(&fx.workspace, "b.excalidraw", "w1"),
            fx.registry.attach(&fx.workspace, "b.excalidraw", "w2"),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(a.session(), b.session()));
        assert_eq!(fx.registry.lock_sessions().sessions.len(), 1);
        assert_eq!(a.session().attach_count(), 2);
    }

    #[tokio::test]
    async fn push_fans_accepted_to_others_only_and_acks_sender() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        let (_hb, mut rxb) = attach(&fx, "b.excalidraw", "w2").await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();

        // Sender: ack only, NO own echo (clients reconcile content,
        // they do not replay a log).
        let a_frames = drain(&mut rxa);
        assert_eq!(types(&a_frames), ["push-ok"], "{a_frames:?}");
        assert_eq!(a_frames[0]["version"], 1);

        // Peer: the accepted values.
        let b_frames = drain(&mut rxb);
        assert_eq!(types(&b_frames), ["update"]);
        assert_eq!(b_frames[0]["version"], 1);
        assert_eq!(b_frames[0]["elements"][0]["id"], "x");
        assert!(
            b_frames[0].get("appState").is_none(),
            "appState omitted when the push did not carry it"
        );
        assert!(b_frames[0].get("files").is_none());

        let st = ha.session().lock_state();
        assert!(st.session_state.is_dirty());
        assert_eq!(st.version, 1);
    }

    #[tokio::test]
    async fn push_ok_says_whether_the_push_changed_the_scene() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        // A newer element changes the authority's scene; an older one
        // loses the merge and changes nothing.
        ha.push(vec![elem("x", 6, 11, "a1")], None, None).unwrap();
        ha.push(vec![elem("x", 4, 99, "a1")], None, None).unwrap();

        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["push-ok", "push-ok"], "{frames:?}");
        assert_eq!(
            [frames[0].get("changed"), frames[1].get("changed")],
            [Some(&json!(true)), Some(&json!(false))],
            "each push-ok says whether its push changed the scene: {frames:?}"
        );
    }

    #[tokio::test]
    async fn discarded_push_acks_without_fan_or_dirt() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        let (_hb, mut rxb) = attach(&fx, "b.excalidraw", "w2").await;
        drain(&mut rxa);
        drain(&mut rxb);

        // Older version: the stored element wins, nothing changes.
        ha.push(vec![elem("x", 4, 99, "a1")], None, None).unwrap();
        let a_frames = drain(&mut rxa);
        assert_eq!(types(&a_frames), ["push-ok"]);
        assert_eq!(a_frames[0]["version"], 0, "no version bump");
        assert_eq!(drain(&mut rxb).len(), 0, "nothing fans");
        let st = ha.session().lock_state();
        assert!(
            !st.session_state.is_dirty(),
            "discarded push leaves no dirt"
        );
    }

    #[tokio::test]
    async fn replace_fence_defers_to_lifecycle_and_requires_an_attachment() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (mut handle, mut rx) = attach(&fx, "b.excalidraw", "w").await;
        handle.enable_replace_retry();
        let session = handle.session();
        drain(&mut rx);
        session.lock_state().fence_attaches();
        let offer = || handle.push(vec![elem("x", 1, 2, "a1")], None, None);
        session.closed.store(true, Ordering::Relaxed);
        assert!(matches!(offer(), Err(PushError::Closed)));
        session.closed.store(false, Ordering::Relaxed);
        {
            let _freeze = fx.registry.freeze();
            assert!(matches!(offer(), Err(PushError::Resetting)));
        }
        session.lock_state().move_state = Some(MoveState::Flagged { owner: 1 });
        assert!(matches!(offer(), Err(PushError::Moving)));
        // The close and the freeze answer before a move's hold does.
        session.closed.store(true, Ordering::Relaxed);
        assert!(
            matches!(offer(), Err(PushError::Closed)),
            "a push to a closed session a move holds is refused closed"
        );
        session.closed.store(false, Ordering::Relaxed);
        {
            let _freeze = fx.registry.freeze();
            assert!(
                matches!(offer(), Err(PushError::Resetting)),
                "a push to a session a move holds, under a freeze, is refused resetting"
            );
        }
        session.lock_state().move_state = None;
        session.lock_state().session_state = SessionState::Removed;
        assert!(matches!(offer(), Err(PushError::Removed)));
        session.lock_state().session_state = SessionState::Clean;
        assert!(drain(&mut rx).is_empty());
        offer().unwrap();
        assert_eq!(types(&drain(&mut rx)), ["retry-push"]);
        let mut st = session.lock_state();
        assert!(!st.recovery_pending && !st.session_state.is_dirty());
        st.attaches.remove(&handle.attach_id());
        drop(st);
        assert!(matches!(offer(), Err(PushError::Closed)));
    }

    #[tokio::test]
    async fn push_rejects_malformed_and_oversized_and_closed() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        let err = ha.push(vec![json!({"nope": 1})], None, None).unwrap_err();
        assert!(matches!(err, PushError::Scene(SceneError::Invalid(_))));

        let big = "x".repeat(TEXT_WRITE_LIMIT as usize + 16);
        let err = ha
            .push(
                vec![json!({"id": "big", "version": 1, "versionNonce": 1, "text": big})],
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, PushError::Scene(SceneError::TooLarge { .. })));

        ha.session().closed.store(true, Ordering::Relaxed);
        let err = ha.push(vec![], None, None).unwrap_err();
        assert!(matches!(err, PushError::Closed));
        ha.session().closed.store(false, Ordering::Relaxed);
    }

    #[tokio::test]
    async fn cursor_fans_to_others_snapshots_and_cleans_up() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        let (hb, mut rxb) = attach(&fx, "b.excalidraw", "w2").await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.cursor(
            120.5,
            -33.25,
            Some("selection".into()),
            Some(vec!["x".into()]),
        );
        assert_eq!(drain(&mut rxa).len(), 0, "own cursor is not echoed");
        let frames = drain(&mut rxb);
        assert_eq!(types(&frames), ["cursor"]);
        assert_eq!(frames[0]["id"], ha.attach_id());
        assert_eq!(frames[0]["w"], "w1");
        assert_eq!(frames[0]["x"], 120.5);
        assert_eq!(frames[0]["y"], -33.25);
        assert_eq!(frames[0]["tool"], "selection");
        assert_eq!(frames[0]["selected"], json!(["x"]));

        // A later attach sees the cursor in its snapshot.
        let (_hc, mut rxc) = attach(&fx, "b.excalidraw", "w3").await;
        let frames = drain(&mut rxc);
        assert_eq!(frames[0]["cursors"][0]["id"], ha.attach_id());

        // Detach fans cursor-gone to the survivors.
        let a_id = ha.attach_id();
        drop(ha);
        let frames = drain(&mut rxb);
        assert_eq!(types(&frames), ["cursor-gone"]);
        assert_eq!(frames[0]["id"], a_id);
        assert_eq!(hb.session().attach_count(), 2);
    }

    #[tokio::test]
    async fn flush_debounces_writes_file_form_and_stamps_token() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        drain(&mut rxa);

        // Inside the debounce window nothing flushes.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let on_disk: Value =
            serde_json::from_str(&fx.workspace.read_text("b.excalidraw").unwrap()).unwrap();
        assert_eq!(on_disk["elements"], json!([]), "debounce holds");

        // Past the debounce the file form lands, the token is adopted,
        // and the clients hear about it. The flush's self-write note is read
        // as of before the flush, so a host that takes longer than the note's
        // window over the write still reads the note the flush made.
        backdate_dirty(ha.session());
        let flushed_from = Instant::now();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let text = fx.workspace.read_text("b.excalidraw").unwrap();
        let on_disk: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(on_disk["type"], "excalidraw");
        assert_eq!(on_disk["source"], "chan");
        assert_eq!(on_disk["elements"][0]["id"], "x");
        assert!(fx
            .self_writes
            .should_suppress_at("b.excalidraw", flushed_from));
        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["flush"]);
        assert_eq!(frames[0]["dirty"], false);
        assert!(frames[0]["mtime_ns"].is_string());
        let st = ha.session().lock_state();
        assert!(!st.session_state.is_dirty());
        assert!(st.flushed_mtime_ns.is_some());
        assert_eq!(frames[0]["size"], text.len() as u64);
        assert_eq!(
            frames[0]["size"],
            fx.workspace.stat("b.excalidraw").unwrap().size
        );
    }

    #[tokio::test]
    async fn snapshot_attach_receives_the_flushed_size() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        drain(&mut rxa);
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let saved = drain(&mut rxa);
        let text = fx.workspace.read_text("b.excalidraw").unwrap();

        let (_hb, mut rxb) = attach(&fx, "b.excalidraw", "w2").await;
        let frames = drain(&mut rxb);
        assert_eq!(types(&frames), ["snapshot"]);
        assert_eq!(frames[0]["dirty"], false);
        assert_eq!(frames[0]["mtime_ns"], saved[0]["mtime_ns"]);
        assert_eq!(frames[0]["size"], text.len() as u64);
        assert_eq!(
            frames[0]["size"],
            fx.workspace.stat("b.excalidraw").unwrap().size
        );
    }

    #[tokio::test]
    async fn push_persists_recovery_on_flusher_tick_not_ack_path() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let sidecar = fx
            .workspace
            .paths()
            .editor_sessions
            .join("v1/scenes/b.excalidraw.json");
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;

        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        assert!(
            !sidecar.exists(),
            "the ack path must not write the recovery sidecar"
        );

        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            sidecar.exists(),
            "the flusher tick must persist pending recovery"
        );
        let record: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!(record["authority_version"], 1);
        let authority = Scene::parse(record["authority"].as_str().unwrap()).unwrap();
        assert!(authority.element("x").is_some());
    }

    #[tokio::test]
    async fn push_after_recovery_capture_stays_pending_for_next_tick() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let sidecar = fx
            .workspace
            .paths()
            .editor_sessions
            .join("v1/scenes/b.excalidraw.json");
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();

        let captured = handle
            .session()
            .record_capture()
            .expect("a dirty session has a record");
        assert!(!handle.session().lock_state().recovery_pending);
        handle
            .push(vec![elem("y", 1, 5, "a2")], None, None)
            .unwrap();
        assert!(handle.session().lock_state().recovery_pending);

        recovery::store(&fx.workspace, &captured).unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let record: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!(record["authority_version"], 2);
        let authority = Scene::parse(record["authority"].as_str().unwrap()).unwrap();
        assert!(authority.element("x").is_some());
        assert!(authority.element("y").is_some());
    }

    #[tokio::test]
    async fn mutation_during_flush_keeps_the_session_dirty() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();

        // Interleave: capture the flush job, then land another push
        // before the write "completes".
        let job = ha.session().begin_flush().expect("dirty session");
        ha.push(vec![elem("y", 1, 5, "a2")], None, None).unwrap();
        fx.workspace
            .write_text_if_unchanged(
                "b.excalidraw",
                job.expected_mtime_ns,
                job.expected_disk.as_deref(),
                &job.text,
            )
            .unwrap();
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().finish_flush(job.epoch, &stat, &job.text);

        let st = ha.session().lock_state();
        assert!(
            st.session_state.is_dirty(),
            "the mid-flight push must survive as dirt"
        );
        assert_eq!(st.flushed_mtime_ns, stat.mtime_ns, "token still adopted");
    }

    #[tokio::test]
    async fn detach_forces_flush_and_grace_reaps_clean_sessions() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, _rxa) = attach(&fx, "b.excalidraw", "w1").await;
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);

        // The last detach requests a prompt flush; the pass honors it
        // without waiting out the debounce.
        assert!(session.lock_state().flush_now);
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let on_disk: Value =
            serde_json::from_str(&fx.workspace.read_text("b.excalidraw").unwrap()).unwrap();
        assert_eq!(on_disk["elements"][0]["id"], "x");

        // Not yet aged: the reaper leaves it.
        fx.registry.reap_pass();
        assert_eq!(fx.registry.lock_sessions().sessions.len(), 1);

        // Aged past grace and clean: reaped, and the next attach
        // starts a fresh session from disk.
        session.detached_at.store(
            now_unix_millis() - SCENE_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        fx.registry.reap_pass();
        assert_eq!(fx.registry.lock_sessions().sessions.len(), 0);
        assert!(session.closed.load(Ordering::Relaxed));
        let (hc, mut rxc) = attach(&fx, "b.excalidraw", "w3").await;
        let frames = drain(&mut rxc);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["version"], 0, "fresh session");
        assert!(!Arc::ptr_eq(hc.session(), &session));
    }

    #[tokio::test]
    async fn reaper_spares_dirty_sessions() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, _rxa) = attach(&fx, "b.excalidraw", "w1").await;
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);
        session.detached_at.store(
            now_unix_millis() - SCENE_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        // Sabotage the flush so the dirt survives the detach pass.
        session.lock_state().flush_now = false;
        fx.registry.reap_pass();
        assert_eq!(
            fx.registry.lock_sessions().sessions.len(),
            1,
            "unflushed content must never be reaped away"
        );
    }

    /// The document registry's rule for drawings: a tick's sweep tries each
    /// session in the generation its look into the workspace cell read, so
    /// one handed a generation the gate has left writes and admits nothing,
    /// and the session keeps its scene unwritten and the flush its detach
    /// asked for; handed the gate's own, the same sweep writes it.
    #[tokio::test]
    async fn a_drawing_tick_handed_a_generation_the_gate_left_skips_its_write() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, _rxa) = attach(&fx, "b.excalidraw", "w1").await;
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);
        assert!(
            session.lock_state().flush_now,
            "fixture: the last detach asks for a prompt flush"
        );
        let before = fx.workspace.read_text("b.excalidraw").unwrap();
        let gate = &fx.registry.gate;
        let flushes = || -> Vec<u64> {
            gate.test_witness()
                .admissions()
                .into_iter()
                .filter(|record| record.op == Op::Flush && record.keys == ["b.excalidraw"])
                .map(|record| record.generation)
                .collect()
        };
        let left = gate.test_generation();
        gate.test_advance_generation();

        fx.registry
            .flush_pass_in(&fx.workspace, &fx.self_writes, left)
            .await;
        assert_eq!(
            fx.workspace.read_text("b.excalidraw").unwrap(),
            before,
            "a drawing tick handed a generation the gate left wrote the scene"
        );
        {
            let st = session.lock_state();
            assert!(
                st.session_state.is_dirty() && st.flush_now,
                "a drawing tick handed a generation the gate left took what the session owes"
            );
        }
        assert_eq!(
            flushes(),
            Vec::<u64>::new(),
            "a drawing tick handed a generation the gate left was admitted to the path"
        );

        fx.registry
            .flush_pass_in(&fx.workspace, &fx.self_writes, left + 1)
            .await;
        let on_disk: Value =
            serde_json::from_str(&fx.workspace.read_text("b.excalidraw").unwrap()).unwrap();
        assert_eq!(
            on_disk["elements"][0]["id"], "x",
            "a drawing tick handed the gate's generation left the scene unwritten"
        );
        assert!(
            !session.lock_state().session_state.is_dirty(),
            "a drawing tick handed the gate's generation left the session dirty"
        );
        assert_eq!(
            flushes(),
            vec![left + 1],
            "the path's flush admissions are not the one tick's, in the gate's generation"
        );
    }

    /// The record on disk for `path`: its lifecycle word, and whether its
    /// scene holds element `id`; or what the store holds instead.
    fn record_on_disk(fx: &Fixture, path: &str, id: &str) -> String {
        match recovery::read(&fx.workspace, RecoveryKind::Scene, path) {
            Ok(recovery::Stored::Record(record)) => {
                let lifecycle = match record.lifecycle {
                    RecoveryState::Dirty => "dirty",
                    RecoveryState::Conflicted { .. } => "conflicted",
                    RecoveryState::Clean => "clean",
                    RecoveryState::Removed => "removed",
                };
                let holds = record.authority.content.contains(&format!("\"{id}\""));
                format!("{lifecycle} {}", if holds { id } else { "without it" })
            }
            Ok(recovery::Stored::Missing) => "missing".into(),
            Ok(_) | Err(_) => "other".into(),
        }
    }

    /// A clean drawing session the reaper closed, beside the session an
    /// attach built at its path since.
    async fn reaped_and_replaced(fx: &Fixture) -> (Arc<SceneSession>, SceneAttachHandle) {
        let (first, _frames) = attach(fx, "b.excalidraw", "w1").await;
        let reaped = Arc::clone(first.session());
        drop(first);
        reaped.detached_at.store(
            now_unix_millis() - SCENE_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        fx.registry.reap_pass();
        assert!(reaped.closed.load(Ordering::Relaxed), "fixture: reaped");
        let (second, _frames) = attach(fx, "b.excalidraw", "w2").await;
        assert!(!Arc::ptr_eq(second.session(), &reaped), "fixture: replaced");
        (reaped, second)
    }

    /// The drawing twin: a reaped session's late reconcile leaves the record
    /// its replacement stored as it is.
    #[tokio::test]
    async fn a_reaped_drawings_late_reconcile_leaves_its_replacements_record() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (reaped, second) = reaped_and_replaced(&fx).await;
        second
            .push(vec![elem("kept", 1, 5, "a1")], None, None)
            .unwrap();
        second
            .session()
            .persist_record(&fx.workspace)
            .await
            .expect("the replacement's record");
        assert_eq!(
            record_on_disk(&fx, "b.excalidraw", "kept"),
            "dirty kept",
            "fixture"
        );
        reconcile_session(&reaped, &fx.workspace).await;
        assert_eq!(
            record_on_disk(&fx, "b.excalidraw", "kept"),
            "dirty kept",
            "the replacement's record after a late reconcile of the reaped drawing"
        );
    }

    /// The drawing twin: a classic write that reaches a reaped session takes
    /// nothing and leaves no record.
    #[tokio::test]
    async fn a_classic_write_to_a_reaped_drawing_takes_nothing_and_writes_no_record() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (reaped, second) = reaped_and_replaced(&fx).await;
        drop(second);
        let view = reaped.http_write_view();
        let outcome = reaped.apply_http_replace(
            &body(json!([elem("zombie", 1, 5, "a1")])),
            WritePreconditions {
                authority_version: Some(view.authority_version),
                expected_mtime_ns: view.disk_mtime_ns,
                ..WritePreconditions::default()
            },
            fx.registry.freezes(),
        );
        let _ = reaped.persist_record(&fx.workspace).await;
        assert_eq!(
            (
                matches!(outcome, Ok(HttpReplaceOutcome::Applied { .. })),
                reaped.http_read_view().content.contains("\"zombie\""),
                record_on_disk(&fx, "b.excalidraw", "zombie"),
            ),
            (false, false, "missing".to_string()),
            "(applied, the reaped drawing holds it, the record) after a classic write to it"
        );
    }

    /// The drawing twin: the reaper does not close a session while one of
    /// its record writes is in flight.
    #[tokio::test]
    async fn the_reaper_leaves_a_drawing_whose_record_write_is_in_flight() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        drop(handle);
        session.detached_at.store(
            now_unix_millis() - SCENE_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(crate::path_gate::doc_sessions::RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let writing = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the record write was held")
            .expect("gate");
        fx.registry.reap_pass();
        let reaped_while_writing = session.closed.load(Ordering::Relaxed);
        let _ = release.send(());
        let _ = tokio::time::timeout(Duration::from_secs(10), writing).await;
        fx.registry.reap_pass();
        assert_eq!(
            (reaped_while_writing, session.closed.load(Ordering::Relaxed)),
            (false, true),
            "(reaped while its record write was in flight, reaped once it ended)"
        );
    }

    async fn bind_board(
        registry: &Arc<SceneRegistry>,
        workspace: &Arc<Workspace>,
        path: &str,
        resume: bool,
    ) -> SceneAttachHandle {
        let mut handle = registry
            .attach_in(
                workspace,
                path,
                "window",
                registry.gate.test_generation(),
                Some(Board {
                    client: "board",
                    resume,
                }),
            )
            .await
            .unwrap();
        let first = drain(&mut handle.take_frames()).remove(0);
        assert_eq!(first["type"], "snapshot");
        assert_eq!(first["client"], "board");
        assert_eq!(first["path"], path);
        handle
    }

    #[tokio::test]
    async fn a_bound_detached_board_outlives_the_scene_reaper_through_its_grace() {
        use futures::FutureExt;

        let path = "b.excalidraw";
        let fx = fixture(&[(path, &body(json!([])))]);
        let old = bind_board(&fx.registry, &fx.workspace, path, false).await;
        let current = bind_board(&fx.registry, &fx.workspace, path, true).await;
        let session = Arc::clone(current.session());
        tokio::time::pause();
        drop(old);
        tokio::time::advance(Duration::from_secs(61)).await;
        fx.registry.reap_pass();
        assert!(fx.registry.lock_sessions().boards.pins(&session));
        drop(current);
        backdate_detach(&session);
        tokio::time::advance(Duration::from_secs(31)).await;
        fx.registry.reap_pass();
        assert!(Arc::ptr_eq(&fx.registry.get(path).unwrap(), &session));
        tokio::time::advance(Duration::from_secs(30)).await;
        // Expiry and reaping are synchronous. Drop the owner on either
        // side of that call, the only two places it can be suspended.
        let sweep = || async {
            fx.registry.reap_pass();
            std::future::pending::<()>().await;
        };
        drop(sweep());
        assert!(fx.registry.lock_sessions().boards.pins(&session));
        assert!(sweep().now_or_never().is_none());
        assert!(!fx.registry.lock_sessions().boards.pins(&session));
        assert!(fx.registry.get(path).is_none());
    }

    #[tokio::test]
    async fn a_board_resuming_with_no_binding_binds_afresh() {
        let path = "b.excalidraw";
        let to = "target.excalidraw";
        let fx = fixture(&[(path, &body(json!([])))]);
        let initial = bind_board(&fx.registry, &fx.workspace, path, false).await;
        let first = Arc::clone(initial.session());
        drop(initial);
        backdate_detach(&first);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        fx.registry.reap_pass();
        tokio::time::resume();
        assert!(!fx.registry.lock_sessions().boards.pins(&first));

        let rebound = bind_board(&fx.registry, &fx.workspace, path, true).await;
        assert!(!Arc::ptr_eq(rebound.session(), &first));
        assert!(fx.registry.lock_sessions().boards.pins(rebound.session()));
        // An ordinary rename has no durable handoff. The initiating window
        // knows the new spelling from its HTTP response.
        std::fs::rename(fx.root.path().join(path), fx.root.path().join(to)).unwrap();
        let moved = bind_board(&fx.registry, &fx.workspace, to, true).await;
        assert!(!fx.registry.lock_sessions().boards.pins(rebound.session()));
        assert!(fx.registry.lock_sessions().boards.pins(moved.session()));

        let restarted = Arc::new(SceneRegistry::new());
        let replacement = body(json!([elem("new", 1, 1, "a1")]));
        fx.external_write(path, &replacement);
        let fresh = bind_board(&restarted, &fx.workspace, path, true).await;
        assert!(fresh.session().authority_view().0.contains("\"new\""));
        assert!(restarted.lock_sessions().boards.pins(fresh.session()));
    }

    /// Age `session`'s detach past the grace so the next reap pass drops it.
    fn backdate_detach(session: &Arc<SceneSession>) {
        session.detached_at.store(
            now_unix_millis() - SCENE_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
    }

    /// Whether `rx` hears within ten seconds, waited for off the runtime.
    async fn heard_within(rx: std::sync::mpsc::Receiver<()>) -> bool {
        tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)).is_ok())
            .await
            .unwrap()
    }

    /// The drawing twin: a record write whose caller is dropped while its IO
    /// runs keeps the session's record lock until that IO has landed, so the
    /// reaper leaves the session meanwhile and the element pushed to what
    /// holds the path next keeps its record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_record_write_whose_caller_is_dropped_keeps_its_lock_until_it_lands() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        session.test_hold_next_store(crate::path_gate::doc_sessions::StoreGate {
            entered: entered_tx,
            release: release_rx,
            landed: landed_tx,
        });
        let writing = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        assert!(heard_within(entered).await, "fixture: the removal was held");
        writing.abort();
        let _ = writing.await;
        fx.registry.reap_pass();
        let reaped_while_in_flight = session.closed.load(Ordering::SeqCst);
        let (next, _next_frames) = attach(&fx, "b.excalidraw", "w2").await;
        next.push(vec![elem("kept", 1, 5, "a1")], None, None)
            .unwrap();
        let recording = {
            let session = Arc::clone(next.session());
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = release.send(());
        assert!(heard_within(landed).await, "fixture: the removal landed");
        tokio::time::timeout(Duration::from_secs(10), recording)
            .await
            .expect("the pushed element's record write ended")
            .unwrap()
            .expect("the pushed element's record");
        assert_eq!(
            (
                reaped_while_in_flight,
                record_on_disk(&fx, "b.excalidraw", "kept")
            ),
            (false, "dirty kept".to_string()),
            "(reaped while a dropped caller's removal was in flight, the record after it landed)"
        );
    }

    // ---- a drawing's attach, load, record write and reap under its path ----

    /// What an attach changes in `session`: its count of attachments, its
    /// sinks and its detach stamp.
    fn attachment_marks(session: &SceneSession) -> (usize, usize, i64) {
        (
            session.attach_count.load(Ordering::Relaxed),
            session.lock_state().attaches.len(),
            session.detached_at.load(Ordering::Relaxed),
        )
    }

    /// An attach of `path` the gate does not admit: whether it answered
    /// busy, how long it waited, and whether `session` is as it was.
    async fn refused_attach(
        fx: &Fixture,
        path: &str,
        session: &SceneSession,
    ) -> (bool, Duration, bool) {
        let before = attachment_marks(session);
        let start = tokio::time::Instant::now();
        let answer = fx.registry.attach(&fx.workspace, path, "w2").await;
        (
            matches!(answer, Err(AttachError::Busy)),
            start.elapsed(),
            attachment_marks(session) == before,
        )
    }

    /// Whether an attach of `path` attaches; its handle is let go.
    async fn attaches(fx: &Fixture, path: &str) -> bool {
        fx.registry.attach(&fx.workspace, path, "w3").await.is_ok()
    }

    /// Every attach of a drawing is admitted to its path, a live session's
    /// as a first one's: while the path's key is held, while a fence covers
    /// it at its path or at a folder above it, and while the gate is closed,
    /// an attach of a live drawing, attached or detached, answers busy, at
    /// the admission's deadline where it waits, and changes nothing in the
    /// session; once the path is free the same attach attaches.
    #[tokio::test(start_paused = true)]
    async fn an_attach_of_a_live_drawing_is_admitted_to_its_path() {
        let fx = fixture(&[
            ("d/attached.excalidraw", &body(json!([]))),
            ("d/detached.excalidraw", &body(json!([]))),
        ]);
        let (attached, _frames) = attach(&fx, "d/attached.excalidraw", "w1").await;
        let (detached, _gone) = attach(&fx, "d/detached.excalidraw", "w1").await;
        let detached_session = Arc::clone(detached.session());
        drop(detached);
        let gate = Arc::clone(&fx.registry.gate);
        let waited = path_gate::ADMISSION_WAIT;
        for (path, session) in [
            ("d/attached.excalidraw", Arc::clone(attached.session())),
            ("d/detached.excalidraw", detached_session),
        ] {
            let key = gate.test_hold_key(path).await;
            let while_held = refused_attach(&fx, path, &session).await;
            drop(key);
            let once_let_go = attaches(&fx, path).await;

            let mut while_fenced = Vec::new();
            for prefix in [path, "d"] {
                let fence = vec![prefix.to_owned()];
                assert!(
                    gate.fences().try_raise(&fence).is_some(),
                    "fixture: the fence"
                );
                let refused = refused_attach(&fx, path, &session).await;
                gate.fences().lower(&fence);
                while_fenced.push((refused, attaches(&fx, path).await));
            }

            let root = path_gate::top_level(gate.fence(None, None))
                .await
                .expect("fixture: a free tree");
            root.close();
            drop(root);
            let while_closed = refused_attach(&fx, path, &session).await;
            let root = path_gate::top_level(gate.fence(None, None))
                .await
                .expect("fixture: a free tree");
            root.open();
            drop(root);
            let once_open = attaches(&fx, path).await;

            assert_eq!(
                (
                    (while_held, once_let_go),
                    while_fenced,
                    (while_closed, once_open)
                ),
                (
                    ((true, waited, true), true),
                    vec![((true, waited, true), true), ((true, waited, true), true)],
                    ((true, Duration::ZERO, true), true)
                ),
                "{path}: ((busy, waited, unchanged), attached once free) with its key held, \
                 with a fence at its path and at its folder, with the gate closed"
            );
        }
    }

    /// The blocking pool's one thread, held by a job of the test's until the
    /// returned sender lets it go ([`on_a_pool_of_one`]).
    async fn hold_the_pool() -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let job = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            // Ends too when a failed assertion drops the sender.
            let _ = released.recv_timeout(Duration::from_secs(60));
        });
        started
            .await
            .expect("the pool's thread runs the test's job");
        (release, job)
    }

    /// Run `test` on a current-thread runtime whose blocking pool has one
    /// thread: with that thread held ([`hold_the_pool`]), a blocking job
    /// waits for it, and a task that handed its job to the pool is parked
    /// once the test runs again. Its clock is paused, and does not move while
    /// a blocking job runs or a task is ready to run, so no admission's
    /// deadline passes while the test takes its steps.
    fn on_a_pool_of_one(test: impl std::future::Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(test);
    }

    /// Wait until `done` holds, yielding to the runtime's other tasks, and
    /// fail where it does not within ten seconds of the wall clock: a paused
    /// clock does not move while a blocking job runs, so no wait here stands
    /// on it.
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{what} within ten seconds"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Whether `gate` holds no key within ten seconds.
    async fn every_key_let_go(gate: &PathGate) -> bool {
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.test_keys_in_use() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A first attach whose caller is dropped while its load waits for the
    /// blocking pool keeps a share of the path's lease with the load's job:
    /// the path stays held, by the job alone, until the job has run, and
    /// then no key is held.
    #[test]
    fn a_first_attach_whose_caller_is_dropped_holds_its_path_until_its_load_ends() {
        on_a_pool_of_one(async {
            let fx = Arc::new(fixture(&[("b.excalidraw", &body(json!([])))]));
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (read_release, read_released) = tokio::sync::oneshot::channel();
            fx.registry
                .test_hold_next_read(crate::path_gate::doc_sessions::RecordGate {
                    entered: entered_tx,
                    release: read_released,
                });
            let caller = tokio::spawn(path_gate::top_level({
                let fx = Arc::clone(&fx);
                async move {
                    fx.registry
                        .attach(&fx.workspace, "b.excalidraw", "w1")
                        .await
                        .map(drop)
                }
            }));
            entered.await.expect("fixture: the attach reached its read");
            let (pool, held_pool) = hold_the_pool().await;
            let handles = Arc::strong_count(&fx.workspace);
            let _ = read_release.send(());
            // The load's job takes a handle of the workspace as the attach
            // hands it to the pool, and waits there for the pool's thread.
            until("the load's job is handed to the pool", || {
                Arc::strong_count(&fx.workspace) > handles
            })
            .await;
            caller.abort();
            assert!(
                caller.await.unwrap_err().is_cancelled(),
                "fixture: the caller was dropped"
            );
            let holders = fx.registry.gate.test_users("b.excalidraw");
            pool.send(()).unwrap();
            held_pool.await.unwrap();
            assert_eq!(
                (holders, every_key_let_go(&fx.registry.gate).await),
                (1, true),
                "(the path's holders while the dropped attach's load waited, every key let go \
                 once it ran)"
            );
        });
    }

    /// The open's load of a drawing's record whose caller is dropped while
    /// the record's job waits for the blocking pool keeps a share of the
    /// path's lease with the job: the path stays held, by the job alone,
    /// until the job has run, and then no key is held. The load waits for
    /// its admission behind the test's hold on the key, on the paused clock
    /// of [`on_a_pool_of_one`], so its deadline cannot pass meanwhile.
    #[test]
    fn a_record_load_whose_caller_is_dropped_holds_its_path_until_its_job_ends() {
        on_a_pool_of_one(async {
            let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
            leave_dirty_scene_record(&fx, "b.excalidraw", elem("x", 1, 5, "a1")).await;
            let restarted = Arc::new(SceneRegistry::new());
            let key = restarted.gate.test_hold_key("b.excalidraw").await;
            let loader = tokio::spawn({
                let (restarted, workspace) = (Arc::clone(&restarted), Arc::clone(&fx.workspace));
                async move { restarted.load_recoveries(&workspace).await }
            });
            until("the load waits for the path, its records listed", || {
                restarted.gate.test_users("b.excalidraw") == 2
            })
            .await;
            let (pool, held_pool) = hold_the_pool().await;
            let handles = Arc::strong_count(&fx.workspace);
            drop(key);
            until("the record's job is handed to the pool", || {
                Arc::strong_count(&fx.workspace) > handles
            })
            .await;
            loader.abort();
            assert!(
                loader.await.unwrap_err().is_cancelled(),
                "fixture: the caller was dropped"
            );
            let holders = restarted.gate.test_users("b.excalidraw");
            pool.send(()).unwrap();
            held_pool.await.unwrap();
            assert_eq!(
                (holders, every_key_let_go(&restarted.gate).await),
                (1, true),
                "(the path's holders while the dropped load's job waited, every key let go once \
                 it ran)"
            );
        });
    }

    /// A record pass's write of a drawing's record whose caller is dropped
    /// while its I/O runs keeps a share of the path's lease with the job that
    /// owns the record lock: the path stays held, by the job alone, until the
    /// I/O has landed, and then no key is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_record_write_whose_caller_is_dropped_holds_its_path_until_it_lands() {
        let fx = Arc::new(fixture(&[("b.excalidraw", &body(json!([])))]));
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        handle
            .session()
            .test_hold_next_store(crate::path_gate::doc_sessions::StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            });
        let caller = tokio::spawn(path_gate::top_level({
            let fx = Arc::clone(&fx);
            async move {
                fx.registry
                    .record_all_in(&fx.workspace, fx.registry.gate.test_generation())
                    .await
            }
        }));
        assert!(
            heard_within(entered).await,
            "fixture: the record write was held"
        );
        caller.abort();
        assert!(
            caller.await.unwrap_err().is_cancelled(),
            "fixture: the caller was dropped"
        );
        let holders = fx.registry.gate.test_users("b.excalidraw");
        let _ = release.send(());
        assert!(
            heard_within(landed).await,
            "fixture: the record write landed"
        );
        assert_eq!(
            (holders, every_key_let_go(&fx.registry.gate).await),
            (1, true),
            "(the path's holders while the dropped caller's record write was in flight, every \
             key let go once it landed)"
        );
    }

    /// The record write of a flush-and-record pass, here the removal a clean
    /// drawing's record step makes, whose caller is dropped while its I/O
    /// runs keeps a share of the io guard's lease with the job that owns the
    /// record lock: the path stays held, by the job alone, until the I/O has
    /// landed, and then no key is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_flush_and_record_pass_whose_caller_is_dropped_holds_its_path_until_it_lands(
    ) {
        let fx = Arc::new(fixture(&[("b.excalidraw", &body(json!([])))]));
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        handle
            .session()
            .test_hold_next_store(crate::path_gate::doc_sessions::StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            });
        let caller = tokio::spawn(path_gate::top_level({
            let fx = Arc::clone(&fx);
            async move {
                fx.registry
                    .flush_and_record_all(
                        Some(&fx.workspace),
                        &fx.self_writes,
                        fx.registry.gate.test_generation(),
                    )
                    .await
            }
        }));
        assert!(
            heard_within(entered).await,
            "fixture: the record write was held"
        );
        caller.abort();
        assert!(
            caller.await.unwrap_err().is_cancelled(),
            "fixture: the caller was dropped"
        );
        let holders = fx.registry.gate.test_users("b.excalidraw");
        let _ = release.send(());
        assert!(
            heard_within(landed).await,
            "fixture: the record write landed"
        );
        assert_eq!(
            (holders, every_key_let_go(&fx.registry.gate).await),
            (1, true),
            "(the path's holders while the dropped pass's record write was in flight, every key \
             let go once it landed)"
        );
    }

    /// The reaper asks the gate for a drawing's path before it closes the
    /// session, as the document registry's reaper does: a detached clean
    /// drawing past its grace is spared while its key is held and while a
    /// fence covers it, and the next pass once its path is free reaps it.
    #[tokio::test]
    async fn the_reaper_spares_a_drawing_whose_path_is_held_or_fenced() {
        let fx = fixture(&[("d/b.excalidraw", &body(json!([])))]);
        let (handle, _frames) = attach(&fx, "d/b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        let gate = Arc::clone(&fx.registry.gate);
        let key = gate.test_hold_key("d/b.excalidraw").await;
        fx.registry.reap_pass();
        let reaped_while_held = session.closed.load(Ordering::SeqCst);
        drop(key);
        let fence = vec!["d".to_owned()];
        assert!(
            gate.fences().try_raise(&fence).is_some(),
            "fixture: the fence"
        );
        fx.registry.reap_pass();
        let reaped_while_fenced = session.closed.load(Ordering::SeqCst);
        gate.fences().lower(&fence);
        fx.registry.reap_pass();
        assert_eq!(
            (
                reaped_while_held,
                reaped_while_fenced,
                session.closed.load(Ordering::SeqCst),
                fx.registry.get("d/b.excalidraw").is_none(),
            ),
            (false, false, true, true),
            "(reaped while its key was held, reaped while a fence covered it, reaped once its \
             path was free, gone from the registry)"
        );
    }

    /// The reaper closes only the session its map holds at the path: a
    /// session the pass looked at that the map no longer holds at its path,
    /// here a replaced one left in the map beside its replacement as a
    /// pass's snapshot of the sessions still holds it, is not closed, and
    /// the replacement stays in the map at the path.
    #[tokio::test]
    async fn the_reaper_closes_no_drawing_its_map_no_longer_holds_at_the_path() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (first, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let replaced = Arc::clone(first.session());
        drop(first);
        backdate_detach(&replaced);
        fx.registry.lock_sessions().sessions.remove("b.excalidraw");
        let (current, _current_frames) = attach(&fx, "b.excalidraw", "w2").await;
        assert!(
            !Arc::ptr_eq(current.session(), &replaced),
            "fixture: replaced"
        );
        fx.registry
            .lock_sessions()
            .sessions
            .insert("a pass's snapshot".to_owned(), Arc::clone(&replaced));
        fx.registry.reap_pass();
        assert_eq!(
            (
                replaced.closed.load(Ordering::SeqCst),
                fx.registry
                    .get("b.excalidraw")
                    .is_some_and(|live| Arc::ptr_eq(&live, current.session())),
            ),
            (false, true),
            "(the replaced session closed, its replacement the map's session at the path)"
        );
    }

    /// The drawing twin: a reload that leaves a detached conflicted drawing
    /// clean removes its record before the reaper can close the session.
    #[tokio::test]
    async fn a_drawings_reload_reaped_before_its_record_step_leaves_no_record() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        handle.push(vec![local_element], None, None).unwrap();
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        session.merge_disk(disk, &stat);
        session.persist_record(&fx.workspace).await.unwrap();
        assert_eq!(
            record_on_disk(&fx, "b.excalidraw", "x"),
            "conflicted x",
            "fixture: the conflict's record"
        );
        drop(handle);
        backdate_detach(&session);
        let resolution = session
            .reload_conflict(&fx.workspace, fx.registry.freezes(), &ChosenOver::UNNAMED)
            .await;
        fx.registry.reap_pass();
        session.persist_recovery(&fx.workspace).await;
        assert_eq!(
            (
                resolution == Resolution::Resolved,
                record_on_disk(&fx, "b.excalidraw", "x")
            ),
            (true, "missing".to_string()),
            "(resolved, the record) after a reload the reaper closed before its record step"
        );
    }

    /// The drawing twin: the reaper does not close a clean session whose
    /// record removal is still due.
    #[tokio::test]
    async fn the_reaper_leaves_a_clean_drawing_whose_record_removal_is_due() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        session.test_mark_record_pending();
        fx.registry.reap_pass();
        let reaped_while_due = session.closed.load(Ordering::SeqCst);
        session.persist_pending_recovery(&fx.workspace).await;
        fx.registry.reap_pass();
        assert_eq!(
            (reaped_while_due, session.closed.load(Ordering::SeqCst)),
            (false, true),
            "(reaped while its record removal was due, reaped once it ran)"
        );
    }

    /// A change of a drawing session's state that a test cancels at its
    /// record step.
    #[derive(Clone, Copy, Debug)]
    enum Change {
        /// A reload that resolves a conflict to the file's scene.
        ReloadToClean,
        /// A reload that resolves a conflict over the file's removal.
        ReloadToRemoved,
        /// An overwrite of a conflict whose write lands.
        Overwrite,
        /// A flush of a dirty scene that lands.
        Flush,
    }

    /// The drawing twin: a reload, an overwrite or a flush whose caller is
    /// dropped while its record step waits for the record lock leaves the
    /// session's record due, so the flusher's next tick writes or removes it
    /// before the reaper may close the session, and no record of the state
    /// the session left stays for the next open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_change_whose_record_step_is_cancelled_strands_no_record() {
        for change in [
            Change::ReloadToClean,
            Change::ReloadToRemoved,
            Change::Overwrite,
            Change::Flush,
        ] {
            let mut baseline_element = elem("x", 1, 1, "a1");
            baseline_element["x"] = json!(10);
            let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
            let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
            let session = Arc::clone(handle.session());
            let mut local_element = elem("x", 2, 2, "a1");
            local_element["x"] = json!(20);
            handle.push(vec![local_element], None, None).unwrap();
            match change {
                Change::ReloadToClean | Change::Overwrite => {
                    let mut disk_element = elem("x", 2, 3, "a1");
                    disk_element["x"] = json!(30);
                    let disk = body(json!([disk_element]));
                    fx.external_write("b.excalidraw", &disk);
                    let stat = fx.workspace.stat("b.excalidraw").unwrap();
                    session.merge_disk(disk, &stat);
                }
                Change::ReloadToRemoved => {
                    std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
                    session.mark_removed();
                }
                Change::Flush => {}
            }
            session.persist_record(&fx.workspace).await.unwrap();
            let before = record_on_disk(&fx, "b.excalidraw", "x");
            assert_eq!(
                before,
                if matches!(change, Change::Flush) {
                    "dirty x"
                } else {
                    "conflicted x"
                },
                "fixture: {change:?}"
            );
            drop(handle);
            backdate_detach(&session);
            // The flusher's tick writes the record of the state the session
            // holds now, under the record lock ...
            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, release_rx) = std::sync::mpsc::channel();
            let (landed_tx, landed) = std::sync::mpsc::channel();
            session.test_mark_record_pending();
            session.test_hold_next_store(crate::path_gate::doc_sessions::StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            });
            let ticking = {
                let session = Arc::clone(&session);
                let workspace = Arc::clone(&fx.workspace);
                tokio::spawn(async move { session.persist_pending_recovery(&workspace).await })
            };
            assert!(
                heard_within(entered).await,
                "fixture: the tick's write was held"
            );
            // ... while the change runs, and its caller is dropped once the
            // change is in and its record step waits for that lock.
            let changing = async {
                match change {
                    Change::ReloadToClean | Change::ReloadToRemoved => {
                        session
                            .reload_conflict(
                                &fx.workspace,
                                fx.registry.freezes(),
                                &ChosenOver::UNNAMED,
                            )
                            .await;
                    }
                    Change::Overwrite => {
                        session
                            .overwrite_conflict(
                                &fx.workspace,
                                &fx.self_writes,
                                fx.registry.freezes(),
                                &ChosenOver::UNNAMED,
                            )
                            .await;
                    }
                    Change::Flush => {
                        flush_session(&session, &fx.workspace, &fx.self_writes).await;
                    }
                }
            };
            let changed = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::pin!(changing);
                loop {
                    tokio::select! {
                        () = &mut changing => return false,
                        () = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                    if !session.holds_unwritten_text() {
                        return true;
                    }
                }
            })
            .await
            .ok();
            assert_eq!(
                changed,
                Some(true),
                "fixture: {change:?} changed the session and waits at its record step"
            );
            let _ = release.send(());
            assert!(
                heard_within(landed).await,
                "fixture: the tick's write landed"
            );
            let _ = tokio::time::timeout(Duration::from_secs(10), ticking).await;
            session.persist_pending_recovery(&fx.workspace).await;
            fx.registry.reap_pass();
            assert_eq!(
                (
                    record_on_disk(&fx, "b.excalidraw", "x"),
                    session.closed.load(Ordering::SeqCst)
                ),
                ("missing".to_string(), true),
                "(the record, the session reaped) after {change:?} was cancelled at its record step"
            );
        }
    }

    /// The drawing twin: a reap pass between a reload's change of the
    /// session and its record step leaves the session, whose record step,
    /// still under `io_lock`, then removes the conflict's record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reap_between_a_drawings_reload_and_its_record_step_leaves_the_session() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        handle.push(vec![local_element], None, None).unwrap();
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        session.merge_disk(disk, &stat);
        session.persist_record(&fx.workspace).await.unwrap();
        drop(handle);
        backdate_detach(&session);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_after_resolve(crate::path_gate::doc_sessions::RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let reloading = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .reload_conflict(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the reload resolved")
            .expect("gate");
        fx.registry.reap_pass();
        let reaped_between = session.closed.load(Ordering::SeqCst);
        let io_held = session.io_lock.try_lock().is_err();
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), reloading)
            .await
            .expect("the reload ended")
            .unwrap();
        fx.registry.reap_pass();
        assert_eq!(
            (
                reaped_between,
                io_held,
                resolution,
                record_on_disk(&fx, "b.excalidraw", "x"),
                session.closed.load(Ordering::SeqCst)
            ),
            (
                false,
                true,
                Resolution::Resolved,
                "missing".to_string(),
                true
            ),
            "(reaped between the reload's change and its record step, io_lock held there, the \
             resolution, the record, reaped after it)"
        );
    }

    /// The drawing twin: a reload of a drawing a close took changes nothing.
    #[tokio::test]
    async fn a_closed_drawings_reload_changes_nothing() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        handle.push(vec![local_element], None, None).unwrap();
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        handle.session().merge_disk(disk, &stat);
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let text_before = session.http_read_view().content;
        let record_before = record_on_disk(&fx, "b.excalidraw", "x");
        let resolution = session
            .reload_conflict(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await;
        assert_eq!(
            (
                resolution,
                session.http_read_view().content == text_before,
                record_on_disk(&fx, "b.excalidraw", "x"),
            ),
            (Resolution::Closed, true, record_before),
            "(the resolution, the closed drawing unchanged, the record) after a reload of it"
        );
    }

    /// The drawing twin: a drawing a close took, met while the editors are
    /// frozen, answers that they are frozen to a classic write and to both
    /// resolves.
    #[tokio::test]
    async fn a_closed_drawing_met_while_frozen_answers_frozen() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let _frozen = fx.registry.freeze();
        let view = session.http_write_view();
        let write = session.apply_http_replace(
            &body(json!([elem("zombie", 1, 5, "a1")])),
            WritePreconditions {
                authority_version: Some(view.authority_version),
                expected_mtime_ns: view.disk_mtime_ns,
                ..WritePreconditions::default()
            },
            fx.registry.freezes(),
        );
        let reload = session
            .reload_conflict(&fx.workspace, fx.registry.freezes(), &ChosenOver::UNNAMED)
            .await;
        let overwrite = session
            .overwrite_conflict(
                &fx.workspace,
                &fx.self_writes,
                fx.registry.freezes(),
                &ChosenOver::UNNAMED,
            )
            .await;
        assert_eq!(
            (
                matches!(write, Ok(HttpReplaceOutcome::Frozen)),
                reload,
                overwrite
            ),
            (true, Resolution::Frozen, Resolution::Frozen),
            "(the write answered frozen, the reload, the overwrite) of a closed drawing while frozen"
        );
    }

    /// The drawing twin: an overwrite of a session a close took writes
    /// neither the file nor a record.
    #[tokio::test]
    async fn a_closed_drawings_overwrite_writes_nothing() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
        let (ha, _rx) = attach(&fx, "b.excalidraw", "w1").await;
        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        ha.push(vec![local_element], None, None).unwrap();
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().merge_disk(disk, &stat);
        let session = Arc::clone(ha.session());
        drop(ha);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let record_before = record_on_disk(&fx, "b.excalidraw", "x");
        let resolution = session
            .overwrite_conflict(
                &fx.workspace,
                &fx.self_writes,
                &Freezes::default(),
                &ChosenOver::UNNAMED,
            )
            .await;
        let on_disk = Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap())
            .unwrap()
            .element("x")
            .unwrap()
            .value["x"]
            .clone();
        assert_eq!(
            (
                resolution == Resolution::Resolved,
                on_disk,
                record_on_disk(&fx, "b.excalidraw", "x"),
            ),
            (false, json!(30), record_before),
            "(resolved, the file's x, the record) after an overwrite of a closed drawing"
        );
    }

    /// The drawing twin: a close sets `closed` only after a record write
    /// queued behind its own ends.
    #[tokio::test]
    async fn a_close_closes_a_drawing_only_after_a_record_write_queued_behind_its_own() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let session = Arc::clone(handle.session());
        drop(handle);
        let (close_entered_tx, close_entered) = tokio::sync::oneshot::channel();
        let (close_release, close_release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(crate::path_gate::doc_sessions::RecordGate {
            entered: close_entered_tx,
            release: close_release_rx,
        });
        let close = {
            let registry = Arc::clone(&fx.registry);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(path_gate::top_level(async move {
                registry
                    .close_all_at_shutdown(Some(&workspace), &SelfWrites::new(), StopKind::Exit)
                    .await
            }))
        };
        tokio::time::timeout(Duration::from_secs(10), close_entered)
            .await
            .expect("the close's record write was held")
            .expect("gate");
        let queued = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_record(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (queued_entered_tx, queued_entered) = tokio::sync::oneshot::channel();
        let (queued_release, queued_release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(crate::path_gate::doc_sessions::RecordGate {
            entered: queued_entered_tx,
            release: queued_release_rx,
        });
        let _ = close_release.send(());
        tokio::time::timeout(Duration::from_secs(10), queued_entered)
            .await
            .expect("the queued record write took the lock next")
            .expect("gate");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let closed_while_it_wrote = session.closed.load(Ordering::SeqCst);
        let _ = queued_release.send(());
        let _ = tokio::time::timeout(Duration::from_secs(10), queued).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), close).await;
        assert_eq!(
            (closed_while_it_wrote, session.closed.load(Ordering::SeqCst)),
            (false, true),
            "(closed while the queued record write held the lock, closed after)"
        );
    }

    /// The drawing twin: an overwrite whose write meets a file changed again
    /// since the conflict was captured keeps the session in its conflict,
    /// and its record says so. The newer write lands between the overwrite's
    /// look and its write.
    #[tokio::test]
    async fn an_overwrite_that_meets_a_newer_disk_write_keeps_the_drawing_conflicted() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        ha.push(vec![local_element], None, None).unwrap();
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().merge_disk(disk, &stat);
        assert!(
            ha.session().conflict_baseline().is_some(),
            "fixture: conflicted"
        );
        let mut again = elem("x", 3, 4, "a1");
        again["x"] = json!(40);
        drain(&mut rx);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        ha.session()
            .test_hold_next_write(crate::path_gate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: release_rx,
            });
        let overwrite = {
            let session = Arc::clone(ha.session());
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .overwrite_conflict(
                        &workspace,
                        &SelfWrites::new(),
                        &Freezes::default(),
                        &ChosenOver::UNNAMED,
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the overwrite's write was held")
            .expect("gate");
        fx.external_write("b.excalidraw", &body(json!([again])));
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), overwrite)
            .await
            .expect("the overwrite ended")
            .unwrap();
        let on_disk = Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap())
            .unwrap()
            .element("x")
            .unwrap()
            .value["x"]
            .clone();
        assert_eq!(
            (
                resolution,
                ha.session().http_read_view().disk_conflicted,
                record_on_disk(&fx, "b.excalidraw", "x"),
                on_disk,
            ),
            (
                Resolution::Failed,
                true,
                "conflicted x".to_string(),
                json!(40)
            ),
            "(resolution, conflicted, the record, the file's x) after an overwrite that met a \
             newer disk write"
        );
    }

    /// The drawing twin: a change pushed while an overwrite's write is under
    /// way, which then fails, is in the conflict the session holds again, at
    /// the session's version, so its record loads.
    #[tokio::test]
    async fn a_change_during_a_failed_overwrite_leaves_a_conflict_its_record_can_load() {
        let mut baseline_element = elem("x", 1, 1, "a1");
        baseline_element["x"] = json!(10);
        let fx = fixture(&[("b.excalidraw", &body(json!([baseline_element])))]);
        let (ha, _rx) = attach(&fx, "b.excalidraw", "w1").await;
        let mut local_element = elem("x", 2, 2, "a1");
        local_element["x"] = json!(20);
        ha.push(vec![local_element], None, None).unwrap();
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        let disk = body(json!([disk_element]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        ha.session().merge_disk(disk, &stat);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        ha.session()
            .test_hold_next_write(crate::path_gate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: release_rx,
            });
        let overwrite = {
            let session = Arc::clone(ha.session());
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .overwrite_conflict(
                        &workspace,
                        &SelfWrites::new(),
                        &Freezes::default(),
                        &ChosenOver::UNNAMED,
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(10), entered)
            .await
            .expect("the overwrite's write was held")
            .expect("gate");
        ha.push(vec![elem("pushed", 1, 9, "a2")], None, None)
            .expect("a push while the overwrite writes");
        ha.session().test_fail_after_preflight();
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), overwrite)
            .await
            .expect("the overwrite ended")
            .expect("overwrite task");
        let (version, conflict_version) = {
            let st = ha.session().lock_state();
            let conflict_version = match &st.session_state {
                SessionState::Conflicted(conflict) => Some(conflict.authority_version),
                _ => None,
            };
            (st.version, conflict_version)
        };
        // The failure the seam made left a directory at the path; the file
        // is put back as the other writer left it before the record loads.
        std::fs::remove_dir(fx.root.path().join("b.excalidraw")).expect("the seam's directory");
        let mut disk_element = elem("x", 2, 3, "a1");
        disk_element["x"] = json!(30);
        fx.workspace
            .write_text("b.excalidraw", &body(json!([disk_element])))
            .unwrap();
        let record = match recovery::read(&fx.workspace, RecoveryKind::Scene, "b.excalidraw") {
            Ok(recovery::Stored::Record(record)) => Some(record),
            _ => None,
        };
        let loads = record.is_some_and(|record| {
            SceneSession::from_recovery(
                "b.excalidraw",
                Some((
                    fx.workspace.read_text("b.excalidraw").unwrap(),
                    fx.workspace.stat("b.excalidraw").unwrap(),
                )),
                None,
                record,
            )
            .is_ok()
        });
        assert_eq!(
            (resolution, conflict_version, loads),
            (Resolution::Failed, Some(version), true),
            "(resolution, the conflict's version, the record loads) after a change during a \
             failed overwrite"
        );
    }

    #[tokio::test]
    async fn reconcile_ignores_own_flush_echo() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        let version_before = ha.session().lock_state().version;

        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().lock_state().version, version_before);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn formatting_only_ring_echo_clears_the_disk_observation() {
        let compact = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &compact)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        std::fs::write(fx.root.path().join("b.excalidraw"), &compact).unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;

        reconcile_session(ha.session(), &fx.workspace).await;

        assert!(
            ha.session()
                .lock_state()
                .session_state
                .content_observation()
                .is_none(),
            "semantically equal scene formatting must settle the echo"
        );
    }

    #[tokio::test]
    async fn restamped_disk_adopt_keeps_durable_bytes_and_settles_its_echo() {
        let seed = body(json!([elem("x", 5, 10, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rx) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rx);
        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#ff0000".into());
        let disk_text = body(json!([edited]));
        let disk_canonical = Scene::parse(&disk_text).unwrap().serialize_file();
        fx.external_write("b.excalidraw", &disk_text);
        ha.session().lock_state().flushed_mtime_ns = None;

        reconcile_session(ha.session(), &fx.workspace).await;

        {
            let mut st = ha.session().lock_state();
            assert_ne!(
                st.scene.serialize_file(),
                disk_canonical,
                "the server restamps adopted merge metadata"
            );
            assert_eq!(
                st.baseline.content, disk_canonical,
                "the durable baseline must retain the bytes represented on disk"
            );
            st.flushed_mtime_ns = None;
        }
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(
            ha.session()
                .lock_state()
                .session_state
                .content_observation()
                .is_none(),
            "nonce-only authority divergence must settle a live echo-ring entry"
        );
    }

    /// Flush once so the session's baseline is the bytes on disk and
    /// its token is the one that flush stamped, which is the state
    /// both halves of the collision have to be tested from.
    async fn flushed_session(fx: &Fixture) -> (SceneAttachHandle, mpsc::UnboundedReceiver<String>) {
        let (ha, mut rxa) = attach(fx, "b.excalidraw", "w1").await;
        ha.push(vec![elem("x", 2, 2, "a1")], None, None).unwrap();
        backdate_dirty(ha.session());
        assert!(
            flush_session(ha.session(), &fx.workspace, &fx.self_writes).await,
            "the setup flush must settle"
        );
        drain(&mut rxa);
        (ha, rxa)
    }

    /// The write half: a session must not commit over bytes it never
    /// observed. An external edit inside the window the token names
    /// leaves the token intact, so the mtime says "untouched" while
    /// the file says otherwise.
    #[tokio::test]
    async fn flush_refuses_to_overwrite_an_edit_that_kept_the_mtime() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = flushed_session(&fx).await;
        let token = ha.session().token().expect("flushed token");

        let mut edited = elem("x", 3, 3, "a1");
        edited["x"] = json!(42);
        let external = body(json!([edited]));
        fx.external_write_keeping_mtime("b.excalidraw", &external, token);
        assert_eq!(
            fx.workspace.stat("b.excalidraw").unwrap().mtime_ns,
            Some(token),
            "the collision this test exists for did not stage"
        );

        ha.push(vec![elem("x", 4, 4, "a1")], None, None).unwrap();
        backdate_dirty(ha.session());
        let settled = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;

        assert!(!settled, "a flush over unobserved bytes is not durable");
        assert_eq!(
            fx.workspace.read_text("b.excalidraw").unwrap(),
            external,
            "the external edit must survive the flush"
        );
        drain(&mut rxa);
    }

    /// The read half: the same collision must not let a hand edit be
    /// read as this session's own flush echo and dropped.
    #[tokio::test]
    async fn external_edit_that_kept_the_mtime_still_fans() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = flushed_session(&fx).await;
        let token = ha.session().token().expect("flushed token");

        let mut edited = elem("x", 3, 3, "a1");
        edited["x"] = json!(42);
        fx.external_write_keeping_mtime("b.excalidraw", &body(json!([edited])), token);

        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        let frames = drain(&mut rxa);
        assert_eq!(
            types(&frames),
            ["update"],
            "a hand edit under our own token is not an echo"
        );
        assert_eq!(frames[0]["elements"][0]["x"], 42);
    }

    #[tokio::test]
    async fn reconcile_merges_hand_edits_with_bumped_versions() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        let (_hb, mut rxb) = attach(&fx, "b.excalidraw", "w2").await;
        drain(&mut rxa);
        drain(&mut rxb);

        // An agent hand-edits the element on disk without touching its
        // version fields.
        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#ff0000".into());
        fx.external_write("b.excalidraw", &body(json!([edited])));
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        for rx in [&mut rxa, &mut rxb] {
            let frames = drain(rx);
            assert_eq!(types(&frames), ["update"], "disk merges fan to everyone");
            let el = &frames[0]["elements"][0];
            assert_eq!(el["strokeColor"], "#ff0000");
            assert_eq!(
                el["version"], 6,
                "bumped past the stored version so client reconciliation adopts it"
            );
        }
        let st = ha.session().lock_state();
        assert!(!st.session_state.is_dirty(), "authority equals disk: clean");
        assert!(st.flushed_mtime_ns.is_some(), "disk token adopted");
    }

    /// The document registry's rule for drawings: a watcher's reconcile is
    /// admitted in the generation its look into the workspace cell read.
    /// Handed one the gate has left, its admission is refused at once: the
    /// session keeps its fold owed for the flusher's tick and its scene as
    /// it was, and its boards hear nothing. Handed the gate's own, the same
    /// reconcile folds the hand edit in.
    #[tokio::test]
    async fn a_reconcile_handed_a_generation_the_gate_left_keeps_its_fold_owed() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        let before = ha.session().authority_view().0;
        let gate = &fx.registry.gate;
        let left = gate.test_generation();
        gate.test_advance_generation();
        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#ff0000".into());
        fx.external_write("b.excalidraw", &body(json!([edited])));

        fx.registry
            .reconcile_event_in(&fx.workspace, modified("b.excalidraw"), left)
            .await;
        assert!(
            ha.session().lock_state().fold_owed,
            "a reconcile handed a generation the gate left owes no fold"
        );
        assert_eq!(
            ha.session().authority_view().0,
            before,
            "a reconcile handed a generation the gate left took the hand edit"
        );
        assert!(
            drain(&mut rxa).is_empty(),
            "a reconcile handed a generation the gate left told the board something"
        );

        fx.registry
            .reconcile_event_in(&fx.workspace, modified("b.excalidraw"), left + 1)
            .await;
        let frames = drain(&mut rxa);
        assert_eq!(
            types(&frames),
            ["update"],
            "a reconcile handed the gate's generation left the hand edit out"
        );
        assert_eq!(frames[0]["elements"][0]["strokeColor"], "#ff0000");
        assert!(
            !ha.session().lock_state().fold_owed,
            "a reconcile handed the gate's generation left the fold owed"
        );
    }

    #[tokio::test]
    async fn reconcile_adopts_token_silently_on_equal_content() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        // Rewrite equivalent content: mtime changes, the scene does
        // not (element values identical; envelope formatting differs,
        // which must not matter).
        fx.external_write("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])));
        let disk_token = fx.workspace.stat("b.excalidraw").unwrap().mtime_ns;
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert_eq!(st.version, 0, "no synthetic update for equal content");
        assert_eq!(st.flushed_mtime_ns, disk_token, "token adopted");
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0, "silent adoption");
    }

    #[tokio::test]
    async fn reconcile_keeps_authority_on_corrupt_disk_content() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        let token_before = ha.session().token();

        std::fs::write(fx.root.path().join("b.excalidraw"), "{not json").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert_eq!(st.version, 0, "authority untouched");
        assert_eq!(
            st.flushed_mtime_ns, token_before,
            "corrupt content must not adopt the token (stalemate surfaces via flush errors)"
        );
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn removed_file_stops_flushing_and_takes_no_push() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Absence corroborates across two observations before the
        // removal fans.
        assert_eq!(drain(&mut rxa).len(), 0, "first absence only parks");
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["removed"]);
        {
            let st = ha.session().lock_state();
            assert_eq!(st.flushed_mtime_ns, None);
            assert!(!st.session_state.is_dirty(), "flush clock stopped");
        }
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.workspace.exists("b.excalidraw"),
            "a deliberate delete is not resurrected"
        );

        // Nor does the next push: the session refuses it and stays removed,
        // and no flush writes the file again.
        let err = ha
            .push(vec![elem("z", 1, 1, "a3")], None, None)
            .unwrap_err();
        assert!(matches!(err, PushError::Removed), "{err:?}");
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.workspace.exists("b.excalidraw"),
            "a push does not bring the file back"
        );
        assert!(ha.session().is_removed());
    }

    /// The drawing twin of the document session's: a file that comes back
    /// after its session turned removed, holding the bytes of that session's
    /// last flush, brings the session back to clean.
    #[tokio::test]
    async fn a_file_recreated_with_its_last_flushs_bytes_brings_a_removed_session_back() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("y", 1, 1, "a2")], None, None).unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let flushed = fx.workspace.read_text("b.excalidraw").unwrap();

        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        let event = |kind| {
            WatchEvent::file(
                kind,
                "b.excalidraw",
                chan_workspace::WorkspaceGeneration::default(),
            )
        };
        fx.registry
            .reconcile_event(&fx.workspace, event(WatchKind::Removed))
            .await;
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(ha.session().is_removed(), "fixture: the removal is held");

        std::fs::write(fx.root.path().join("b.excalidraw"), &flushed).unwrap();
        fx.registry
            .reconcile_event(&fx.workspace, event(WatchKind::Created))
            .await;
        fx.registry.reconcile_all(&fx.workspace).await;
        fx.registry.reconcile_pending(&fx.workspace).await;

        let (_hb, mut rxb) = attach(&fx, "b.excalidraw", "w2").await;
        let heard_removed = drain(&mut rxb)
            .iter()
            .any(|frame| frame["type"] == "removed");
        assert_eq!(
            (
                ha.session().is_removed(),
                heard_removed,
                ha.session().diverts_http_write()
            ),
            (false, false, true),
            "(still removed, a new attach heard removed, diverts a classic write)"
        );
    }

    /// The drawing twin of the document session's: a flush whose caller is
    /// gone while its write runs still leaves the session knowing what it
    /// wrote, so the next change's flush writes over it at once, as over any
    /// of its own, rather than meeting it as a stranger's edit to merge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_whose_caller_is_dropped_mid_write_still_takes_in_its_write() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        let session = Arc::clone(ha.session());
        ha.push(vec![elem("y", 1, 1, "a2")], None, None).unwrap();
        let (held, gate) = crate::path_gate::doc_sessions::HeldWrite::new();
        session.test_hold_in_next_write(gate);
        let flushing = {
            let (session, workspace) = (Arc::clone(&session), Arc::clone(&fx.workspace));
            tokio::spawn(
                async move { flush_session(&session, &workspace, &SelfWrites::new()).await },
            )
        };
        assert!(held.entered(), "fixture: the flush reached its write");
        flushing.abort();
        let _ = flushing.await;
        // The write's job holds the io lock past its caller, until it has
        // taken in what it wrote: no reconcile reads the file in between.
        let held_by_the_job = session.io_lock.try_lock().is_err();
        assert!(held.release_and_end(), "the write's job ended");
        assert!(
            crate::path_gate::doc_sessions::io_free(&session.io_lock).await,
            "the write's job let go of the io lock"
        );
        let taken_in = {
            let st = session.lock_state();
            (
                st.session_state.is_dirty(),
                st.flushed_mtime_ns == fx.workspace.stat("b.excalidraw").unwrap().mtime_ns,
            )
        };

        ha.push(vec![elem("z", 1, 1, "a3")], None, None).unwrap();
        let next = flush_session(&session, &fx.workspace, &fx.self_writes).await;
        let observing = session.lock_state().session_state.has_observation();
        assert_eq!(
            (held_by_the_job, taken_in, next, observing),
            (true, (false, true), true, false),
            "(the io lock held by the write's job once its caller was gone, (dirty, token is \
             the file's) after the dropped flush, the next change's flush wrote, it met a disk \
             edit to fold in)"
        );
    }

    #[tokio::test]
    async fn flush_echo_removed_event_is_not_a_removal() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("x", 1, 1, "a1")], None, None).unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        let token = ha.session().lock_state().flushed_mtime_ns;

        // The flusher's atomic temp+rename surfaces a watcher Removed
        // for a path that still exists on disk; it must reconcile as a
        // flush echo, not a removal.
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        assert_eq!(drain(&mut rxa).len(), 0, "no spurious removed frame");
        let st = ha.session().lock_state();
        assert_eq!(st.flushed_mtime_ns, token, "token untouched");
        assert!(!st.session_state.is_dirty(), "session stays clean");
    }

    #[tokio::test]
    async fn rename_away_still_fans_removed_for_the_source() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        std::fs::rename(
            fx.root.path().join("b.excalidraw"),
            fx.root.path().join("c.excalidraw"),
        )
        .unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::rename(
                    Some("b.excalidraw".into()),
                    Some("c.excalidraw".into()),
                    false,
                    None,
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // The vacated source parks as a pending absence and fans the
        // removal once it corroborates.
        assert_eq!(drain(&mut rxa).len(), 0, "first absence only parks");
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["removed"]);
        assert!(ha.session().lock_state().flushed_mtime_ns.is_none());
    }

    #[tokio::test]
    async fn flush_cas_conflict_enters_conflicted_after_corroboration() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        ha.push(vec![local], None, None).unwrap();
        drain(&mut rxa);

        // Stale the session token: an external write bumps the mtime
        // and changes the same element field incompatibly.
        let mut disk = elem("x", 2, 3, "a1");
        disk["x"] = json!(30);
        fx.external_write("b.excalidraw", &body(json!([disk])));
        backdate_dirty(ha.session());
        let settled = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;

        // The conflict defers to corroboration: nothing merged yet, no
        // failure fanned, the divergent observation parked.
        assert!(!settled, "deferred fold-in is not a settled flush");
        assert!(
            !fx.self_writes.should_suppress("b.excalidraw"),
            "the CAS-conflict arm must cancel its reservation"
        );
        assert_eq!(drain(&mut rxa).len(), 0, "no fan while parked");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.content_observation().is_some());
            assert_eq!(st.flush_failures, 0, "a deferral is not a failure");
        }

        // The observation holds: the identity-aware merge proves the
        // same field overlaps, keeps both sides, and pauses flush.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        let st = ha.session().lock_state();
        let SessionState::Conflicted(conflict) = &st.session_state else {
            panic!("corroborated divergence must enter Conflicted");
        };
        assert_eq!(
            conflict.disk_version,
            content_hash(&fx.workspace.read_text("b.excalidraw").unwrap())
        );
        drop(st);
        let (text, _) = ha.session().authority_view();
        let on_session: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(on_session["elements"][0]["id"], "x");
        assert_eq!(
            on_session["elements"][0]["x"], 20,
            "local authority stays live"
        );
        assert_eq!(drain(&mut rxa).len(), 0, "no actor silently wins");
    }

    #[tokio::test]
    async fn close_all_flushes_fans_closed_and_empties_the_registry() {
        let fx = fixture(&[
            ("a.excalidraw", &body(json!([]))[..]),
            ("b.excalidraw", &body(json!([]))[..]),
        ]);
        let (ha, mut rxa) = attach(&fx, "a.excalidraw", "w1").await;
        let (hb, mut rxb) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        drain(&mut rxb);
        ha.push(vec![elem("x", 1, 1, "a1")], None, None).unwrap();
        drain(&mut rxa);

        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;

        let on_disk: Value =
            serde_json::from_str(&fx.workspace.read_text("a.excalidraw").unwrap()).unwrap();
        assert_eq!(on_disk["elements"][0]["id"], "x", "dirty scene flushed");
        let a_frames = drain(&mut rxa);
        assert_eq!(a_frames.last().unwrap()["type"], "closed");
        assert_eq!(a_frames.last().unwrap()["reason"], "reset");
        assert_eq!(drain(&mut rxb).last().unwrap()["type"], "closed");
        assert_eq!(fx.registry.lock_sessions().sessions.len(), 0);
        assert!(matches!(
            ha.push(vec![], None, None),
            Err(PushError::Closed)
        ));
        assert!(matches!(
            hb.push(vec![], None, None),
            Err(PushError::Closed)
        ));
    }

    #[tokio::test]
    async fn http_replace_fans_bumped_elements_and_marks_dirty() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("angle".into(), json!(45));
        ha.session().apply_replace(&body(json!([edited]))).unwrap();
        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["update"]);
        assert_eq!(frames[0]["elements"][0]["version"], 6);
        let st = ha.session().lock_state();
        assert_eq!(st.version, 1);
        assert!(st.session_state.is_dirty(), "PUT divert flushes explicitly");
        drop(st);

        // Equal content is a no-op.
        let (current, _) = ha.session().authority_view();
        ha.session().apply_replace(&current).unwrap();
        assert_eq!(drain(&mut rxa).len(), 0);
        assert_eq!(ha.session().lock_state().version, 1);

        // Bad bodies are rejected without touching the session.
        let err = ha.session().apply_replace("{nope").unwrap_err();
        assert!(matches!(err, SceneError::Invalid(_)));
        assert_eq!(ha.session().lock_state().version, 1);
    }

    #[tokio::test]
    async fn legacy_oversize_scene_can_shrink_within_its_semantic_budget() {
        let fx = fixture(&[]);
        let mut legacy_element = elem("x", 1, 1, "a1");
        legacy_element
            .as_object_mut()
            .unwrap()
            .insert("text".into(), json!("x".repeat(3 * 1024 * 1024)));
        std::fs::write(
            fx.root.path().join("legacy.excalidraw"),
            body(json!([legacy_element])),
        )
        .unwrap();
        let (ha, mut rx) = attach(&fx, "legacy.excalidraw", "w1").await;
        drain(&mut rx);

        let mut smaller_element = elem("x", 1, 1, "a1");
        smaller_element
            .as_object_mut()
            .unwrap()
            .insert("text".into(), json!("y".repeat(5 * 1024 * 1024 / 2)));
        ha.session()
            .apply_replace(&body(json!([smaller_element])))
            .unwrap();

        assert!(ha.session().authority_view().0.len() > TEXT_WRITE_LIMIT as usize);
    }

    #[tokio::test]
    async fn attach_rejects_invalid_missing_and_corrupt_paths() {
        let fx = fixture(&[("corrupt.excalidraw", "{oops")]);
        for path in ["../escape.excalidraw", "no-such.excalidraw"] {
            let err = fx.registry.attach(&fx.workspace, path, "w1").await.err();
            assert!(
                matches!(err, Some(AttachError::Workspace(_))),
                "attach must fail for {path}"
            );
        }
        let err = fx
            .registry
            .attach(&fx.workspace, "corrupt.excalidraw", "w1")
            .await
            .err();
        assert!(
            matches!(err, Some(AttachError::Scene(SceneError::Invalid(_)))),
            "corrupt scene must not seed a session: {err:?}"
        );
        assert_eq!(fx.registry.lock_sessions().sessions.len(), 0);
    }

    // ---- untrusted-filesystem reconcile guards, mirroring the
    // doc_sessions suite: no lying stat/read may blank a scene, revert
    // flushed mutations, or discard dirty ones. An empty body parses
    // as a valid empty scene, so the empty-read guard is load-bearing
    // here exactly as it is for docs.

    #[tokio::test]
    async fn empty_read_after_flush_is_refused_and_disk_restored() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        // A mutation is confirmed and flushed; disk is good.
        ha.push(vec![elem("y", 1, 1, "a2")], None, None).unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        let flushed = fx.workspace.read_text("b.excalidraw").unwrap();
        assert!(flushed.contains("\"y\""));

        // Another mutation lands (dirty), then the flush's own echo
        // comes back with a re-stamped mtime and an EMPTY read.
        ha.push(vec![elem("z", 1, 1, "a3")], None, None).unwrap();
        drain(&mut rxa);
        std::fs::write(fx.root.path().join("b.excalidraw"), "").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        // Refused: no element tombstoned, no fan, observation parked.
        let (text, _) = ha.session().authority_view();
        let on_session: Value = serde_json::from_str(&text).unwrap();
        let ids: Vec<&str> = on_session["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["x", "y", "z"], "no element lost to the empty read");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "dirty mutation survives");
            assert!(
                st.session_state.content_observation().is_some(),
                "observation parked"
            );
        }
        assert_eq!(drain(&mut rxa).len(), 0, "no fan for the refusal");

        // The adopted token lets the next flush CAS-write the scene
        // back over the suspect empty file.
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let restored = fx.workspace.read_text("b.excalidraw").unwrap();
        assert!(
            restored.contains("\"z\""),
            "scene file restored: {restored}"
        );
    }

    #[tokio::test]
    async fn stale_prewrite_read_is_recognized_as_own_echo() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.session().lock_state().disk_echo.test_freeze_at_seed();

        // Mutation confirmed and flushed: disk carries x and y.
        ha.push(vec![elem("y", 1, 1, "a2")], None, None).unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);

        // The flush's own echo arrives with a re-stamped mtime and the
        // read serves the PRE-write bytes: the exact seed text, still
        // in the echo ring.
        std::fs::write(fx.root.path().join("b.excalidraw"), &seed).unwrap();
        let stale_token = fx.workspace.stat("b.excalidraw").unwrap().mtime_ns;
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        // The authority keeps y; the token is adopted; nothing fans.
        let (text, token) = ha.session().authority_view();
        assert!(text.contains("\"y\""), "flushed mutation survives");
        assert_eq!(token, stale_token, "token adopted from the observation");
        assert_eq!(drain(&mut rxa).len(), 0, "no fan");
    }

    #[tokio::test]
    async fn external_restore_folds_after_echo_ttl() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let changed = body(json!([elem("x", 1, 1, "a1"), elem("y", 1, 1, "a2")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        // The expiry half of this test travels time with `test_age_disk_echo`
        // rather than waiting, so the TTL only has to outlast the real time
        // spent reaching the "still live" assertion below. Keep it far longer
        // than that costs: at 500ms the two reconciles could outrun their own
        // echo entry on a loaded machine, and the live-entry assertion failed
        // as though the entry had never protected authority.
        ha.session().test_set_disk_echo_ttl(Duration::from_secs(30));
        ha.session()
            .lock_state()
            .disk_echo
            .note_written(content_hash(&seed));

        std::fs::write(fx.root.path().join("b.excalidraw"), &changed).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(ha.session().authority_view().0.contains("\"y\""));
        drain(&mut rxa);

        std::fs::write(fx.root.path().join("b.excalidraw"), &seed).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(
            ha.session().authority_view().0.contains("\"y\""),
            "a live echo-ring entry still protects authority"
        );
        assert!(
            ha.session()
                .lock_state()
                .session_state
                .content_observation()
                .is_some(),
            "the restore observation remains scheduled"
        );

        ha.session().test_age_disk_echo(Duration::from_secs(31));
        fx.registry.reconcile_pending(&fx.workspace).await;
        let (text, _) = ha.session().authority_view();
        assert!(!text.contains("\"y\""), "the expired restore folds");
        assert_eq!(types(&drain(&mut rxa)), ["update"]);
    }

    #[tokio::test]
    async fn post_preflight_write_failure_cancels_suppression() {
        let fx = fixture(&[("b.excalidraw", &body(json!([])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("x", 1, 1, "a1")], None, None).unwrap();

        // The strict preflight succeeds, then the hook replaces the
        // target with a directory inside the blocking write task.
        ha.session().test_fail_after_preflight();
        let ok = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.self_writes.should_suppress("b.excalidraw"),
            "a post-preflight failure must cancel watcher suppression"
        );
        assert!(!ok, "failed write must report false");
        assert!(
            ha.session().lock_state().session_state.is_dirty(),
            "authority remains dirty"
        );
        assert!(fx.root.path().join("b.excalidraw").is_dir());

        std::fs::remove_dir(fx.root.path().join("b.excalidraw")).unwrap();
        fx.external_write("b.excalidraw", &body(json!([])));
        ha.session().lock_state().flushed_mtime_ns =
            fx.workspace.stat("b.excalidraw").unwrap().mtime_ns;
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
    }

    #[tokio::test]
    async fn external_edit_into_dirty_session_does_not_discard_authority() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);
        ha.push(vec![elem("y", 1, 1, "a2")], None, None).unwrap();
        drain(&mut rxa);
        assert!(ha.session().lock_state().session_state.is_dirty());

        // A genuine external edit lands while the session is dirty:
        // not our bytes, so it must corroborate before folding in.
        fx.external_write(
            "b.excalidraw",
            &body(json!([elem("x", 1, 1, "a1"), elem("z", 1, 1, "a3")])),
        );
        ha.session().lock_state().flushed_mtime_ns = None;
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        assert_eq!(drain(&mut rxa).len(), 0, "first observation only parks");
        assert!(ha.session().authority_view().0.contains("\"y\""));

        // The observation holds. Distinct identities merge without
        // allowing disk to silently tombstone the local element.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        let (text, _) = ha.session().authority_view();
        let on_session: Value = serde_json::from_str(&text).unwrap();
        let ids: Vec<&str> = on_session["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["x", "y", "z"]);
        assert_eq!(types(&drain(&mut rxa)), ["update"]);
    }

    #[tokio::test]
    async fn transient_absence_does_not_fan_removed() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (ha, mut rxa) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut rxa);

        // A non-atomic replace vanishes the path for one observation;
        // it is back before the corroborating re-check.
        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(drain(&mut rxa).len(), 0, "absence only parks");
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_some());

        std::fs::write(fx.root.path().join("b.excalidraw"), &seed).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_none());
        for f in drain(&mut rxa) {
            assert_ne!(f["type"], "removed");
        }
    }

    #[tokio::test]
    async fn an_unanswerable_probe_does_not_fan_removed() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        let scene = Scene::parse(&seed).unwrap();

        // The production trigger is a stalled mount answering ENOTCONN,
        // which no unit test can raise without a real broken filesystem.
        // What the reconciler has to get right is narrower and stageable:
        // a probe that answers with an ERROR rather than a value says
        // nothing about the file, and must never be read as "the user
        // deleted this". A path the workspace refuses to resolve is the
        // one such error a test can produce in process; the errno half of
        // the classification is chan-workspace's own
        // `transport_errnos_are_not_not_found`.
        let session = Arc::new(SceneSession::new(
            "nope/../b.excalidraw",
            &seed,
            scene,
            &stat,
        ));
        let mut handle = fx
            .registry
            .register_attach(
                &mut fx.registry.lock_sessions(),
                Arc::clone(&session),
                "w1",
                fx.registry.gate.test_generation(),
                None,
            )
            .unwrap()
            .expect("a fresh session accepts an attachment");
        let mut rx = handle.take_frames();
        drain(&mut rx);

        reconcile_session(&session, &fx.workspace).await;
        // If the first pass recorded a pending removal, age it past
        // `CORROBORATE_AFTER` so the second pass would confirm it: a reconciler
        // that reads the probe error as absence then fans `removed`, which the
        // assertions below catch. A reconciler that records nothing runs the
        // same two passes.
        if session
            .lock_state()
            .session_state
            .removal_observation()
            .is_some()
        {
            session.test_backdate_pending_removal();
        }
        reconcile_session(&session, &fx.workspace).await;

        for f in drain(&mut rx) {
            assert_ne!(
                f["type"], "removed",
                "an unreachable probe is not a deletion"
            );
        }
        assert!(
            !matches!(session.lock_state().session_state, SessionState::Removed),
            "the session holds while the probe cannot answer"
        );
    }

    /// A drawing whose folder is replaced by a regular file is not known to
    /// be gone: the look at its path fails, and a failed look is no answer.
    /// A clean drawing's reconcile, past the corroboration wait, keeps its
    /// session, and a conflicted drawing's reload fails rather than taking
    /// the file as removed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_drawing_whose_folder_becomes_a_file_is_not_taken_as_gone() {
        let mut baseline = elem("x", 1, 1, "a1");
        baseline["x"] = json!(10);
        let seed = body(json!([baseline]));
        let fx = fixture(&[("d/a.excalidraw", &seed), ("d/b.excalidraw", &seed)]);
        let (clean, mut clean_frames) = attach(&fx, "d/a.excalidraw", "w1").await;
        let (conflicted, mut conflicted_frames) = attach(&fx, "d/b.excalidraw", "w1").await;
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        conflicted.push(vec![local], None, None).unwrap();
        let mut disk = elem("x", 2, 3, "a1");
        disk["x"] = json!(30);
        let disk = body(json!([disk]));
        fx.external_write("d/b.excalidraw", &disk);
        let stat = fx.workspace.stat("d/b.excalidraw").unwrap();
        conflicted.session().merge_disk(disk, &stat);
        let state = |session: &Arc<SceneSession>| {
            let st = session.lock_state();
            match st.session_state {
                SessionState::Clean => "clean",
                SessionState::Dirty { .. } => "dirty",
                SessionState::Observing { .. } => "observing",
                SessionState::Conflicted(_) => "conflicted",
                SessionState::Removed => "removed",
            }
        };
        assert_eq!(
            (state(clean.session()), state(conflicted.session())),
            ("clean", "conflicted"),
            "fixture: (the clean drawing, the conflicted drawing) before"
        );
        drain(&mut clean_frames);
        drain(&mut conflicted_frames);

        std::fs::remove_dir_all(fx.root.path().join("d")).unwrap();
        std::fs::write(fx.root.path().join("d"), "a file where the folder was").unwrap();
        reconcile_session(clean.session(), &fx.workspace).await;
        if clean
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_some()
        {
            backdate_pending_removal(clean.session());
        }
        reconcile_session(clean.session(), &fx.workspace).await;
        let reload = conflicted
            .session()
            .reload_conflict(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await;

        let heard_removed = |frames: &mut mpsc::UnboundedReceiver<String>| {
            drain(frames).iter().any(|frame| frame["type"] == "removed")
        };
        assert_eq!(
            (
                state(clean.session()),
                heard_removed(&mut clean_frames),
                reload,
                state(conflicted.session()),
                heard_removed(&mut conflicted_frames),
            ),
            ("clean", false, Resolution::Failed, "conflicted", false),
            "(the clean drawing, its page heard `removed`, the reload, the conflicted drawing, \
             its page heard `removed`) after the folder became a file"
        );
    }

    use crate::path_gate::doc_sessions::held_cell;

    fn modified(path: &str) -> WatchEvent {
        WatchEvent::file(
            WatchKind::Modified,
            path,
            chan_workspace::WorkspaceGeneration::default(),
        )
    }

    #[test]
    fn the_flusher_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (stop, stopped) = watch::channel(false);
            let _flusher = spawn_flusher(
                Arc::new(SceneRegistry::new()),
                cell,
                Arc::new(SelfWrites::new()),
                stopped,
                None,
            );
            stop
        });
        assert!(
            free,
            "the drawing flusher's tick waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[test]
    fn the_flusher_told_to_stop_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (stop, stopped) = watch::channel(false);
            let _flusher = spawn_flusher(
                Arc::new(SceneRegistry::new()),
                cell,
                Arc::new(SelfWrites::new()),
                stopped,
                None,
            );
            stop.send(true).expect("the flusher listens");
            stop
        });
        assert!(
            free,
            "the drawing flusher told to stop waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[test]
    fn the_reconciler_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (events, _) = broadcast::channel(16);
            let (stop, stopped) = watch::channel(false);
            let _reconciler = spawn_reconciler(
                Arc::new(SceneRegistry::new()),
                cell,
                events.subscribe(),
                stopped,
            );
            events
                .send(modified("b.excalidraw"))
                .expect("the reconciler listens");
            (events, stop)
        });
        assert!(
            free,
            "the drawing reconciler waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_met_by_a_held_cell_is_reconciled_once_the_cell_is_let_go() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))]);
        let (ha, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let (events, _) = broadcast::channel(16);
        let (_stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let _reconciler = spawn_reconciler(
            fx.registry.clone(),
            cell.clone(),
            events.subscribe(),
            stopped,
        );
        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#ff0000".into());
        fx.external_write("b.excalidraw", &body(json!([edited])));

        let met = held_cell::while_held(&cell, || {
            events
                .send(modified("b.excalidraw"))
                .expect("the reconciler listens");
            // No value is queued once the reconciler, the only receiver, has
            // taken it. It takes one event at a time and looks into the cell
            // for each before it takes the next, so once it has taken a
            // second it has met the held cell with the first. The second
            // names a path with no session: only the reconcile owed to the
            // first can fold the outside write in.
            let took_the_first = held_cell::within(held_cell::MUST_HAPPEN, || events.is_empty());
            events
                .send(modified("no-session.excalidraw"))
                .expect("the reconciler listens");
            took_the_first && held_cell::within(held_cell::MUST_HAPPEN, || events.is_empty())
        });
        assert!(met, "the reconciler never took its events");

        let reconciled = held_cell::within(held_cell::MUST_HAPPEN, || {
            ha.session().authority_view().0.contains("#ff0000")
        });
        assert!(
            reconciled,
            "an event that met a held workspace cell was never reconciled: the session reads {}",
            ha.session().authority_view().0
        );
    }

    /// A flusher told to stop while the workspace cell is held, as a reset
    /// or an import holds it through a wait that ends busy, keeps looking
    /// past the point where it says that the cell is still held. Once the
    /// cell is let go with its workspace in it, the flusher flushes what
    /// the session holds, closes it and ends: the stop sent inside the hold
    /// is the only one it is sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flusher_told_to_stop_flushes_after_a_long_hold_that_ends_busy() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let mut moved = elem("x", 2, 2, "a1");
        moved
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#0000ff".into());
        ha.push(vec![moved], None, None).unwrap();
        let (stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let flusher = spawn_flusher(
            fx.registry.clone(),
            cell.clone(),
            Arc::new(SelfWrites::new()),
            stopped,
            None,
        );

        held_cell::while_held(&cell, || {
            stop.send(true).expect("the flusher listens");
            std::thread::sleep(held_cell::A_LONG_HOLD);
        });

        assert!(
            held_cell::within(held_cell::MUST_HAPPEN, || flusher.is_finished()),
            "the drawing flusher told to stop never ended once the cell was let go"
        );
        assert!(
            fx.workspace
                .read_text("b.excalidraw")
                .unwrap()
                .contains("#0000ff"),
            "the flusher told to stop left an edit unflushed beside a hold that ended busy"
        );
        assert!(
            fx.registry.get("b.excalidraw").is_none(),
            "the flusher told to stop left a session open"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flusher_told_to_stop_flushes_once_a_held_cell_is_let_go() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let mut moved = elem("x", 2, 2, "a1");
        moved
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#00ff00".into());
        ha.push(vec![moved], None, None).unwrap();
        let (stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let flusher = spawn_flusher(
            fx.registry.clone(),
            cell.clone(),
            Arc::new(SelfWrites::new()),
            stopped,
            None,
        );

        held_cell::while_held(&cell, || {
            stop.send(true).expect("the flusher listens");
            // Let go before the flusher says that the cell is still held.
            std::thread::sleep(Duration::from_millis(300));
        });

        assert!(
            held_cell::within(held_cell::MUST_HAPPEN, || flusher.is_finished()),
            "the drawing flusher told to stop never ended"
        );
        assert!(
            fx.workspace
                .read_text("b.excalidraw")
                .unwrap()
                .contains("#00ff00"),
            "the flusher told to stop ended beside a cell that was let go and left an \
             edit unflushed"
        );
    }

    /// Nothing in a flusher told to stop bounds its looking: the abort of
    /// the tenant's task owner is what ends it, and the abort flushes
    /// nothing. The clock is paused, so the hold lasts as long as the
    /// flusher's own looks take to cross it.
    #[tokio::test(start_paused = true)]
    async fn a_stopped_flusher_looks_while_the_cell_is_held_and_ends_at_its_abort() {
        let fx = fixture(&[("b.excalidraw", &body(json!([elem("x", 1, 1, "a1")])))]);
        let (ha, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        let mut moved = elem("x", 2, 2, "a1");
        moved
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#00ff00".into());
        ha.push(vec![moved], None, None).unwrap();
        let (stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        // Held before the flusher starts, so no tick of it flushes the edit.
        let hold = held_cell::hold(&cell);
        let flusher = spawn_flusher(
            fx.registry.clone(),
            cell.clone(),
            Arc::new(SelfWrites::new()),
            stopped,
            None,
        );

        stop.send(true).expect("the flusher listens");
        tokio::time::sleep(held_cell::A_HOLD_PAST_ANY_GRACE).await;
        assert!(
            !flusher.is_finished(),
            "the drawing flusher told to stop ended by itself beside a cell still held"
        );

        flusher.abort();
        let ended = flusher.await;
        assert!(
            ended.is_err_and(|error| error.is_cancelled()),
            "the drawing flusher did not end as an aborted task"
        );
        assert!(
            matches!(read_cell(&cell, &fx.registry.gate), CellRead::Held),
            "the cell was let go before the flusher ended"
        );
        assert!(
            fx.registry.get("b.excalidraw").is_some(),
            "the flusher's session is gone, though nothing has flushed it"
        );
        assert!(
            !fx.workspace
                .read_text("b.excalidraw")
                .unwrap()
                .contains("#00ff00"),
            "an aborted flusher flushed its session"
        );
        drop(hold);
    }

    // ---- the open-time load, flush reports, the removed state -------------

    /// Leave the scene's dirty record behind as a process that ended before
    /// its flush does.
    async fn leave_dirty_scene_record(fx: &Fixture, path: &str, element: Value) {
        let (handle, mut frames) = attach(fx, path, "w-before").await;
        drain(&mut frames);
        handle.push(vec![element], None, None).unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drop(handle);
    }

    #[tokio::test]
    async fn the_open_merges_a_scene_record_with_a_disk_edit_to_another_element() {
        let seed = body(json!([elem("x", 1, 1, "a1"), elem("y", 1, 1, "a2")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        leave_dirty_scene_record(&fx, "b.excalidraw", local).await;
        let mut outside = elem("y", 2, 3, "a2");
        outside["x"] = json!(30);
        fx.external_write(
            "b.excalidraw",
            &body(json!([elem("x", 1, 1, "a1"), outside])),
        );

        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("b.excalidraw").expect("a loaded session");
        assert!(!session.http_read_view().disk_conflicted);
        assert!(session.detached_at.load(Ordering::Relaxed) > 0);
        let scene = Scene::parse(&session.http_read_view().content).unwrap();
        let xs: Vec<_> = scene
            .elements_snapshot()
            .into_iter()
            .map(|element| (element["id"].clone(), element["x"].clone()))
            .collect();
        assert!(xs.contains(&(json!("x"), json!(20))), "{xs:?}");
        assert!(xs.contains(&(json!("y"), json!(30))), "{xs:?}");
    }

    /// After a merge at load, an outside edit that keeps the file's time is
    /// caught by the flush's check of the bytes the merge read: the edit
    /// survives the flush.
    #[tokio::test]
    async fn a_recovered_scene_merge_does_not_overwrite_an_edit_that_kept_the_file_time() {
        let canonical = |elements: Value| Scene::parse(&body(elements)).unwrap().serialize_file();
        let seed = canonical(json!([elem("x", 1, 1, "a1"), elem("y", 1, 1, "a2")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        leave_dirty_scene_record(&fx, "b.excalidraw", local).await;
        let mut outside = elem("y", 2, 3, "a2");
        outside["x"] = json!(30);
        fx.external_write(
            "b.excalidraw",
            &canonical(json!([elem("x", 1, 1, "a1"), outside])),
        );
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("b.excalidraw").expect("a loaded session");
        assert!(!session.http_read_view().disk_conflicted, "the load merged");
        let kept = fx.workspace.stat("b.excalidraw").unwrap().mtime_ns.unwrap();
        let mut later = elem("y", 3, 4, "a2");
        later["x"] = json!(40);
        let edit = canonical(json!([elem("x", 1, 1, "a1"), later]));
        fx.external_write_keeping_mtime("b.excalidraw", &edit, kept);
        flush_session(&session, &fx.workspace, &fx.self_writes).await;
        let disk = Scene::parse(&fx.workspace.read_text("b.excalidraw").unwrap()).unwrap();
        assert_eq!(
            disk.element("y").map(|y| y.value["x"].clone()),
            Some(json!(40)),
            "the outside edit is on disk"
        );
    }

    #[tokio::test]
    async fn the_open_keeps_a_scene_record_whose_file_is_gone_as_a_draft() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("d/b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "d/b.excalidraw", elem("x", 2, 2, "a1")).await;
        std::fs::remove_file(fx.root.path().join("d/b.excalidraw")).unwrap();

        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(draft, "recovered-d-b");
        let primary = fx
            .workspace
            .drafts_dir()
            .join(draft)
            .join("recovered-d-b.excalidraw");
        assert!(Scene::parse(&std::fs::read_to_string(primary).unwrap()).is_ok());
        assert!(restarted.get("d/b.excalidraw").is_none());
    }

    #[tokio::test]
    async fn the_first_failed_scene_write_tells_every_attached_canvas() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        let (_peer, mut peer_frames) = attach(&fx, "b.excalidraw", "w2").await;
        drain(&mut frames);
        drain(&mut peer_frames);
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        handle.session().test_fail_after_preflight();
        assert!(!flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);
        let errors = drain(&mut peer_frames)
            .into_iter()
            .filter(|frame| frame["type"] == "flush" && frame["error"].is_string())
            .count();
        assert_eq!(errors, 1);
        let (_late, mut late_frames) = attach(&fx, "b.excalidraw", "w3").await;
        assert_eq!(types(&drain(&mut late_frames)), vec!["snapshot", "flush"]);
    }

    #[tokio::test]
    async fn an_attach_to_a_removed_scene_hears_removed_after_its_snapshot() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        // A session turns removed once its file is gone.
        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        handle.session().mark_removed();
        let (_late, mut late_frames) = attach(&fx, "b.excalidraw", "w2").await;
        assert_eq!(types(&drain(&mut late_frames)), vec!["snapshot", "removed"]);
    }

    /// As a removed document session, a removed drawing session keeps no
    /// flush error from before.
    #[tokio::test]
    async fn a_removed_scene_keeps_no_flush_error() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        {
            let mut st = handle.session().lock_state();
            st.flush_failures = 1;
            st.last_flush_error = Some("disk full".into());
        }
        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        handle.session().mark_removed();
        let (_late, mut late_frames) = attach(&fx, "b.excalidraw", "w2").await;
        assert_eq!(types(&drain(&mut late_frames)), vec!["snapshot", "removed"]);
    }

    // ---- what the document side pins, for drawings ------------------------

    /// A storage reset or a shutdown flushes each drawing once, then closes
    /// it; when that write fails the canvas hears it before `closed`.
    #[tokio::test]
    async fn a_close_whose_only_scene_flush_fails_tells_the_canvas_before_closed() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        drain(&mut frames);
        handle.session().test_fail_after_preflight();
        let unwritten = fx
            .registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        let seen = drain(&mut frames);
        let kinds: Vec<&str> = seen
            .iter()
            .map(|frame| {
                if frame["error"].is_string() {
                    "flush-error"
                } else {
                    frame["type"].as_str().unwrap_or("?")
                }
            })
            .collect();
        assert_eq!(kinds, vec!["flush-error", "closed"], "{seen:?}");
        assert_ne!(
            seen[0]["error"], CLOSED_UNWRITTEN_ERROR,
            "the error is the flush's own"
        );
        assert_eq!(unwritten.unwritten, vec!["b.excalidraw".to_string()]);
    }

    /// A shutdown that finds the workspace cell gone flushes nothing and
    /// writes no record: a drawing whose last change reached neither its
    /// file nor its record says so and is kept, not closed; a clean one
    /// closes.
    #[tokio::test]
    async fn a_close_with_no_workspace_keeps_a_scene_that_reached_no_record() {
        let seed = body(json!([]));
        let fx = fixture(&[("a.excalidraw", &seed), ("b.excalidraw", &seed)]);
        let (dirty, mut dirty_frames) = attach(&fx, "a.excalidraw", "w1").await;
        let (_clean, mut clean_frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut dirty_frames);
        drain(&mut clean_frames);
        dirty.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        drain(&mut dirty_frames);
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        let seen = drain(&mut dirty_frames);
        assert_eq!(types(&seen), vec!["flush"], "{seen:?}");
        assert!(seen[0]["error"].is_string());
        assert!(
            fx.registry
                .get("a.excalidraw")
                .is_some_and(|session| Scene::parse(&session.authority_view().0)
                    .unwrap()
                    .element("x")
                    .is_some()),
            "the close let go of a drawing no record holds"
        );
        assert_eq!(types(&drain(&mut clean_frames)), vec!["closed"]);
    }

    /// A close keeps open a drawing whose change reached neither its file
    /// nor its record (a read-only folder and a read-only record
    /// directory): the session stays in its registry with the change and its
    /// attachment, hears no `closed`, and takes the next change.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_keeps_a_drawing_that_reached_neither_its_file_nor_its_record() {
        use std::os::unix::fs::PermissionsExt;
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        let records = fx.workspace.paths().editor_sessions.join("v1/scenes");
        std::fs::create_dir_all(&records).unwrap();
        let root = fx.root.path().to_path_buf();
        let mode = |dir: &std::path::Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o555);
        mode(&records, 0o555);
        let privileged = std::fs::write(root.join("probe"), b"").is_ok()
            || std::fs::write(records.join("probe"), b"").is_ok();
        let _closed = fx
            .registry
            .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
            .await;
        let kept = fx.registry.get("b.excalidraw").is_some_and(|session| {
            Scene::parse(&session.authority_view().0)
                .unwrap()
                .element("x")
                .is_some()
        });
        let seen: Vec<String> = drain(&mut frames)
            .iter()
            .map(|frame| frame["type"].as_str().unwrap_or("?").to_string())
            .collect();
        let pushed = handle.push(vec![elem("y", 1, 6, "a2")], None, None);
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert!(
            kept,
            "the close let go of a drawing it could neither write nor record"
        );
        assert!(!seen.iter().any(|kind| kind == "closed"), "{seen:?}");
        assert!(
            pushed.is_ok(),
            "the kept drawing refused a change: {pushed:?}"
        );
    }

    /// A drawing's record write that fails leaves the record pending: the
    /// flusher's next tick tries it again, and a close with no workspace to
    /// write a record to keeps the session, whose change no record holds.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_drawings_record_write_that_fails_leaves_the_record_pending() {
        use std::os::unix::fs::PermissionsExt;
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        let records = fx.workspace.paths().editor_sessions.join("v1/scenes");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = std::fs::write(records.join("probe"), b"").is_ok();
        handle.session().persist_recovery(&fx.workspace).await;
        let pending = handle.session().lock_state().recovery_pending;
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert!(pending, "a failed record write left the record settled");
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        assert!(
            fx.registry.get("b.excalidraw").is_some(),
            "the close let go of a drawing no record holds"
        );
    }

    /// A drawing's classic write is held by no record until the write that
    /// follows records it: a close with no workspace to write a record to
    /// keeps the session.
    #[tokio::test]
    async fn a_replaced_drawing_is_kept_by_a_close_until_a_record_holds_it() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace(&body(json!([elem("x", 1, 5, "a1")])))
            .unwrap();
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        assert!(
            fx.registry.get("b.excalidraw").is_some_and(|session| {
                Scene::parse(&session.authority_view().0)
                    .unwrap()
                    .element("x")
                    .is_some()
            }),
            "the close let go of a replaced drawing no record holds"
        );
    }

    /// A drawing's close takes no change while it runs, as a document's:
    /// every push from its first record write to its last is refused, and
    /// the close lets the session go over the scene it wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawing_close_takes_no_change_while_it_runs() {
        let seed = body(json!([]));
        let fx = Arc::new(fixture(&[("b.excalidraw", &seed)]));
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        handle.session().persist_recovery(&fx.workspace).await;
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move {
                fx.registry
                    .close_all("reset", Some(&fx.workspace), &fx.self_writes)
                    .await
            })
        };
        let mut pushes = Vec::new();
        let mut nonce = 10;
        let closed = crate::path_gate::doc_sessions::at_each_gate(
            |gate| session.test_hold_next_record(gate),
            closing,
            |_| {
                nonce += 1;
                pushes.push(handle.push(vec![elem("y", 1, nonce, "a2")], None, None));
            },
        )
        .await;
        assert!(pushes.len() >= 2, "fixture: the close wrote {pushes:?}");
        assert!(
            pushes
                .iter()
                .all(|pushed| matches!(pushed, Err(PushError::Resetting))),
            "a push during the close was taken: {pushes:?}"
        );
        assert_eq!(
            (closed.kept.len(), closed.unwritten.len()),
            (0, 0),
            "the close of a written drawing kept {:?} and left unwritten {:?}",
            closed.kept,
            closed.unwritten
        );
        let on_disk = std::fs::read_to_string(fx.root.path().join("b.excalidraw")).unwrap();
        let written = Scene::parse(&on_disk).unwrap();
        assert!(written.element("x").is_some() && written.element("y").is_none());
    }

    /// A drawing's close whose flush and record write both held while its
    /// session took a newer scene in between, here once by a replace no
    /// freeze stops, writes that scene too before it calls the session kept,
    /// as a document's close does: this close lets the session go over the
    /// newer scene.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawing_close_writes_again_a_scene_that_changed_after_its_record() {
        let seed = body(json!([]));
        let fx = Arc::new(fixture(&[("b.excalidraw", &seed)]));
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move {
                fx.registry
                    .close_all("reset", Some(&fx.workspace), &fx.self_writes)
                    .await
            })
        };
        let closed = crate::path_gate::doc_sessions::at_each_gate(
            |gate| session.test_hold_next_record(gate),
            closing,
            |write| {
                if write == 2 {
                    session
                        .apply_replace(&body(json!([elem("x", 1, 5, "a1"), elem("y", 1, 6, "a2")])))
                        .unwrap();
                }
            },
        )
        .await;
        assert_eq!(
            (closed.kept.len(), closed.unwritten.len()),
            (0, 0),
            "the close kept {:?} and left unwritten {:?} with every write holding",
            closed.kept,
            closed.unwritten
        );
        let on_disk = std::fs::read_to_string(fx.root.path().join("b.excalidraw")).unwrap();
        assert!(
            Scene::parse(&on_disk).unwrap().element("y").is_some(),
            "the close let the session go without writing its newer scene"
        );
        assert!(fx.registry.get("b.excalidraw").is_none());
    }

    #[tokio::test]
    async fn scene_flush_all_names_the_paths_whose_scene_is_not_written() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("a.excalidraw", &seed), ("b.excalidraw", &seed)]);
        let (dirty, _frames) = attach(&fx, "a.excalidraw", "w1").await;
        dirty.push(vec![elem("y", 1, 5, "a2")], None, None).unwrap();
        let (conflicted, _conflict_frames) = attach(&fx, "b.excalidraw", "w1").await;
        let disk = body(json!([elem("z", 1, 1, "a1")]));
        fx.external_write("b.excalidraw", &disk);
        let stat = fx.workspace.stat("b.excalidraw").unwrap();
        conflicted.session().test_force_conflict(disk, &stat);
        assert_eq!(
            fx.registry.flush_all(&fx.workspace, &fx.self_writes).await,
            vec!["b.excalidraw".to_string()],
            "the dirty one is written; the conflict is not"
        );
        let written = Scene::parse(&fx.workspace.read_text("a.excalidraw").unwrap()).unwrap();
        assert!(written.element("y").is_some());
        assert_eq!(fx.registry.sessions_snapshot().len(), 2, "nothing closed");
    }

    #[tokio::test]
    async fn the_open_sweeps_clean_removed_and_skipped_scene_records() {
        let seed = body(json!([]));
        let fx = fixture(&[("clean.excalidraw", &seed), ("removed.excalidraw", &seed)]);
        let store = fx.workspace.editor_sessions().unwrap();
        let write = |path: &str, json: Value| {
            store
                .write_atomic_stream(
                    &format!("v1/scenes/{path}.json"),
                    chan_workspace::AtomicWriteKind::Bytes,
                    |sink| sink.write_chunk(json.to_string().as_bytes()),
                )
                .unwrap();
        };
        let record = |path: &str, state: Value| {
            json!({
                "format": 1, "kind": "scene", "path": path,
                "authority": seed, "authority_version": 0, "write_budget": 1024,
                "flushed_mtime_ns": null,
                "baseline": {"content": seed, "content_hash": content_hash(&seed),
                              "mtime_ns": null, "authority_version": 0},
                "lifecycle": state,
            })
        };
        write(
            "clean.excalidraw",
            record("clean.excalidraw", json!({"state": "clean"})),
        );
        write(
            "removed.excalidraw",
            record("removed.excalidraw", json!({"state": "removed"})),
        );
        write(
            "skipped.excalidraw",
            json!({"format": 1, "kind": "scene", "path": "skipped.excalidraw", "skipped": true}),
        );
        write("corrupt.excalidraw", json!({"not": "a record"}));

        let registry = Arc::new(SceneRegistry::new());
        load_on_blocking(&registry, &fx.workspace).await;
        assert!(registry.sessions_snapshot().is_empty());
        assert_eq!(
            recovery::list(&fx.workspace, RecoveryKind::Scene).unwrap(),
            Vec::<String>::new(),
            "settled records are swept; one the reader cannot use is set aside"
        );
        assert!(fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/scenes/corrupt.excalidraw.json")
            .is_file());
        assert!(matches!(
            registry.recovery_notices().as_slice(),
            [RecoveryNotice::Unusable { path, .. }] if path == "corrupt.excalidraw"
        ));
    }

    /// A drawing record whose scenes this reader cannot read is set aside by
    /// the attach that meets it, before the session it builds from the file
    /// can remove or write over it, and the attach tells of it.
    #[tokio::test]
    async fn an_attach_sets_aside_a_scene_record_whose_drawing_it_cannot_read() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let unreadable = json!({
            "format": 1, "kind": "scene", "path": "b.excalidraw",
            "authority": "not a drawing", "authority_version": 1, "write_budget": 1024,
            "flushed_mtime_ns": null,
            "baseline": {"content": "c", "content_hash": content_hash("c"),
                          "mtime_ns": null, "authority_version": 0},
            "lifecycle": {"state": "dirty"},
        })
        .to_string();
        fx.workspace
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(
                "v1/scenes/b.excalidraw.json",
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| sink.write_chunk(unreadable.as_bytes()),
            )
            .unwrap();
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        assert!(!handle.session().holds_unwritten_text());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/scenes/b.excalidraw.json");
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), unreadable);
        assert!(!scene_record_exists(&fx, "b.excalidraw"));
        let notices = fx.registry.recovery_notices();
        assert!(
            matches!(
                notices.as_slice(),
                [RecoveryNotice::Unusable { path, reason, .. }]
                    if path == "b.excalidraw" && reason.contains("drawing")
            ),
            "{notices:?}"
        );
    }

    #[tokio::test]
    async fn the_open_skips_a_drawing_that_already_has_a_session() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let live = Arc::clone(handle.session());
        load_on_blocking(&fx.registry, &fx.workspace).await;
        assert!(Arc::ptr_eq(
            &live,
            &fx.registry.get("b.excalidraw").unwrap()
        ));
    }

    /// The open-time load holds each drawing's path lock, as an attach does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_open_loads_a_scene_record_under_its_paths_lock() {
        let seed = body(json!([]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "b.excalidraw", elem("x", 1, 5, "a1")).await;
        let restarted = Arc::new(SceneRegistry::new());
        let held = restarted.gate.test_hold_key("b.excalidraw").await;
        let loader = {
            let restarted = Arc::clone(&restarted);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { restarted.load_recoveries(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            restarted.get("b.excalidraw").is_none(),
            "nothing is loaded while the path's lock is held"
        );
        drop(held);
        loader.await.unwrap();
        assert!(restarted.get("b.excalidraw").is_some());
    }

    // ---- what the open-time load keeps ------------------------------------

    async fn load_on_blocking(registry: &Arc<SceneRegistry>, workspace: &Arc<Workspace>) {
        registry.load_recoveries(workspace).await;
    }

    fn scene_record_exists(fx: &Fixture, path: &str) -> bool {
        fx.workspace
            .paths()
            .editor_sessions
            .join(format!("v1/scenes/{path}.json"))
            .exists()
    }

    /// A directory at a drawing record's path is not a file that is gone:
    /// the record's scene is not moved to a draft, and the path keeps it.
    #[tokio::test]
    async fn the_open_keeps_a_scene_record_whose_path_is_a_directory_now() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "b.excalidraw", elem("x", 2, 2, "a1")).await;
        std::fs::remove_file(fx.root.path().join("b.excalidraw")).unwrap();
        std::fs::create_dir(fx.root.path().join("b.excalidraw")).unwrap();
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert!(fx.workspace.list_drafts().unwrap().is_empty());
        assert!(scene_record_exists(&fx, "b.excalidraw"));
        assert!(restarted.get("b.excalidraw").is_some());
    }

    /// A session an attach builds from a record that settles clean, because
    /// the file holds the recovered scene, leaves no record behind.
    #[tokio::test]
    async fn a_scene_session_an_attach_builds_from_a_record_updates_the_record() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "b.excalidraw", elem("x", 2, 2, "a1")).await;
        let recorded = {
            let raw = std::fs::read(
                fx.workspace
                    .paths()
                    .editor_sessions
                    .join("v1/scenes/b.excalidraw.json"),
            )
            .unwrap();
            let record: Value = serde_json::from_slice(&raw).unwrap();
            record["authority"].as_str().unwrap().to_string()
        };
        // The file got the scene before the process ended.
        fx.external_write("b.excalidraw", &recorded);
        let restarted = Arc::new(SceneRegistry::new());
        let mut handle = restarted
            .attach(&fx.workspace, "b.excalidraw", "w1")
            .await
            .unwrap();
        drain(&mut handle.take_frames());
        assert!(!handle.session().holds_unwritten_text());
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(!scene_record_exists(&fx, "b.excalidraw"));
    }

    /// A recovered drawing's draft keeps its drawing as primary beside an
    /// image.
    #[tokio::test]
    async fn a_recovered_drawing_draft_keeps_its_drawing_as_primary_beside_an_attachment() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("d/b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "d/b.excalidraw", elem("x", 2, 2, "a1")).await;
        std::fs::remove_file(fx.root.path().join("d/b.excalidraw")).unwrap();
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        std::fs::write(
            fx.workspace.drafts_dir().join(draft).join("image.png"),
            b"png",
        )
        .unwrap();
        let inspected = fx
            .workspace
            .inspect_draft(draft)
            .expect("a recovered drawing draft with an attachment");
        let primary = fx
            .workspace
            .drafts_dir()
            .join(draft)
            .join(&inspected.primary_path);
        let scene = Scene::parse(&std::fs::read_to_string(primary).unwrap()).unwrap();
        assert_eq!(scene.element("x").map(|x| x.version), Some(2));
    }

    /// A drawing record whose path now runs through a file where a
    /// directory was is a drawing whose file is gone: it becomes a draft.
    #[tokio::test]
    async fn the_open_keeps_a_scene_record_under_a_parent_that_became_a_file_as_a_draft() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("d/b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "d/b.excalidraw", elem("x", 2, 2, "a1")).await;
        std::fs::remove_dir_all(fx.root.path().join("d")).unwrap();
        std::fs::write(fx.root.path().join("d"), "a file now").unwrap();
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(draft, "recovered-d-b");
        assert!(!scene_record_exists(&fx, "d/b.excalidraw"));
    }

    /// A write to a recovered drawing's draft through the draft file facade
    /// that meets the open's load between its keep of the draft and the
    /// removal of the record (made at the record's unlink, as a page's save
    /// then) is refused: the draft is held against writes until the record
    /// is gone, and holds the recovered drawing when it goes.
    #[tokio::test]
    async fn a_drawing_draft_write_before_its_records_removal_is_refused() {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("d/b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "d/b.excalidraw", elem("x", 2, 2, "a1")).await;
        std::fs::remove_file(fx.root.path().join("d/b.excalidraw")).unwrap();
        let written = Arc::new(Mutex::new(None));
        let writing = {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let (workspace, written) = (Arc::clone(&fx.workspace), Arc::clone(&written));
            stages::observe(move |at, named, reached| {
                if at == root.as_path()
                    && named == "v1/scenes/d/b.excalidraw.json"
                    && reached == Stage::Unlink
                {
                    let attempt = workspace.draft_id("recovered-d-b").and_then(|id| {
                        let _pin = workspace.pin_draft("recovered-d-b", &id)?;
                        workspace.draft_files()?.write_text(
                            "recovered-d-b/recovered-d-b.excalidraw",
                            &id,
                            "edited",
                        )
                    });
                    *written.lock().unwrap() = Some(attempt);
                }
                Ok(())
            })
        };
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        drop(writing);
        let written = written.lock().unwrap().take();
        assert!(
            !scene_record_exists(&fx, "d/b.excalidraw"),
            "the record goes"
        );
        let kept = std::fs::read_to_string(
            fx.workspace
                .drafts_dir()
                .join("recovered-d-b/recovered-d-b.excalidraw"),
        )
        .unwrap();
        assert!(
            Scene::parse(&kept).is_ok(),
            "the draft holds the recovered drawing: {kept}"
        );
        assert!(
            matches!(written, Some(Err(ChanError::BusyDraft { .. }))),
            "the write at the record's removal is refused: {written:?}"
        );
    }
    /// A drawing's draft that the open's keep proved is told of whatever
    /// the record's removal then answers: with the removal `Unknown` (its
    /// unlink took, its directory's sync failed) or `NotDone`, the load
    /// holds the drawing in conflict with the gone file, and the registry
    /// tells of both the draft and that conflict. Once that session is
    /// closed and the path loaded again in the same process, the same draft
    /// is proven with no second copy, the record goes, and the draft is told
    /// of once.
    #[tokio::test]
    async fn a_drawing_draft_is_told_of_whatever_its_records_removal_answers() {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        for (label, stage, named) in [
            ("unknown", Stage::UnlinkDirSync, "v1/scenes/d"),
            ("not done", Stage::Unlink, "v1/scenes/d/b.excalidraw.json"),
        ] {
            let seed = body(json!([elem("x", 1, 1, "a1")]));
            let fx = fixture(&[("d/b.excalidraw", &seed)]);
            leave_dirty_scene_record(&fx, "d/b.excalidraw", elem("x", 2, 2, "a1")).await;
            std::fs::remove_file(fx.root.path().join("d/b.excalidraw")).unwrap();
            let fired = Arc::new(AtomicUsize::new(0));
            let failing = {
                let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
                let fired = Arc::clone(&fired);
                stages::observe(move |at, rel, reached| {
                    if at == root.as_path()
                        && rel == named
                        && reached == stage
                        && fired.fetch_add(1, Ordering::SeqCst) == 0
                    {
                        return Err(std::io::Error::other("injected failure"));
                    }
                    Ok(())
                })
            };
            let restarted = Arc::new(SceneRegistry::new());
            load_on_blocking(&restarted, &fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "{label}: the hook fired");
            let notices = restarted.recovery_notices();
            let draft = RecoveryNotice::Draft {
                path: "d/b.excalidraw".to_string(),
                draft: "recovered-d-b".to_string(),
                draft_id: fx.workspace.draft_id("recovered-d-b").unwrap(),
                cause: crate::path_gate::collab_sessions::DraftCause::Recovery,
            };
            let conflict = RecoveryNotice::Conflict {
                path: "d/b.excalidraw".to_string(),
            };
            assert_eq!(
                notices,
                vec![draft.clone(), conflict],
                "{label}: the draft and the conflict are told of"
            );
            assert!(
                restarted.get("d/b.excalidraw").is_some(),
                "{label}: the drawing is held in conflict"
            );

            let closed = restarted
                .close_all("test", Some(&fx.workspace), &fx.self_writes)
                .await;
            assert_eq!(
                closed.kept,
                Vec::<String>::new(),
                "{label}: the close let go"
            );
            load_on_blocking(&restarted, &fx.workspace).await;
            let drafts: Vec<String> = fx
                .workspace
                .list_drafts()
                .unwrap()
                .into_iter()
                .map(|draft| draft.name)
                .collect();
            assert_eq!(
                (restarted.recovery_notices(), drafts),
                (vec![draft], vec!["recovered-d-b".to_string()]),
                "{label}: (notices, drafts) after the second load"
            );
            assert!(
                !scene_record_exists(&fx, "d/b.excalidraw"),
                "{label}: the record goes"
            );
        }
    }

    /// The warning that a drawing's recovery became a conflict lasts while
    /// the conflict does, as a document's.
    #[tokio::test]
    async fn a_recovered_scene_conflict_notice_ends_with_its_conflict() {
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        leave_dirty_scene_record(&fx, "b.excalidraw", elem("x", 2, 2, "a1")).await;
        // An outside edit no merge takes: the file is no drawing now.
        fx.external_write("b.excalidraw", "not a drawing");
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices().len(), 1, "a conflict notice");
        let session = restarted.get("b.excalidraw").unwrap();
        assert_eq!(
            session
                .overwrite_conflict(
                    &fx.workspace,
                    &fx.self_writes,
                    &Freezes::default(),
                    &ChosenOver::UNNAMED
                )
                .await,
            Resolution::Resolved
        );
        assert_eq!(
            restarted.recovery_notices(),
            Vec::new(),
            "a resolved recovery is no longer a warning"
        );
    }

    /// A drawing's record that fails one read for an I/O error is not a
    /// record this reader cannot use: the open leaves it where it is and
    /// tells of nothing, and a later open that can read it loads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_scene_record_that_fails_one_read_is_loaded_once_readable() {
        use std::os::unix::fs::PermissionsExt;
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("b.excalidraw", &seed)]);
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        leave_dirty_scene_record(&fx, "b.excalidraw", local).await;
        let store = fx.workspace.paths().editor_sessions.clone();
        let record = store.join("v1/scenes/b.excalidraw.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let left = (
            record.is_file(),
            store.join("unusable/scenes/b.excalidraw.json").exists(),
            restarted.get("b.excalidraw").is_some(),
            restarted.recovery_notices(),
        );
        if record.is_file() {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 file");
            return;
        }
        assert_eq!(
            left,
            (true, false, false, Vec::new()),
            "the open over a drawing's record it could not read"
        );
        let again = Arc::new(SceneRegistry::new());
        load_on_blocking(&again, &fx.workspace).await;
        assert!(again.get("b.excalidraw").is_some());
    }

    /// A drawing the load cannot look at, behind a directory it may not
    /// search, is not a drawing that is gone: the record stays, no draft is
    /// made, and a later open that can see the file loads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_open_keeps_a_scene_record_whose_file_it_cannot_look_at() {
        use std::os::unix::fs::PermissionsExt;
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("sub/b.excalidraw", &seed)]);
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        leave_dirty_scene_record(&fx, "sub/b.excalidraw", local).await;
        let sub = fx.root.path().join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sub).is_ok();
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (
                scene_record_exists(&fx, "sub/b.excalidraw"),
                fx.workspace.list_drafts().unwrap().len(),
                restarted.recovery_notices(),
                restarted.get("sub/b.excalidraw").is_some(),
            ),
            (true, 0, Vec::new(), false),
            "the record of a drawing the open could not look at"
        );
        let again = Arc::new(SceneRegistry::new());
        load_on_blocking(&again, &fx.workspace).await;
        assert!(again.get("sub/b.excalidraw").is_some());
    }

    /// A directory of the drawing records that cannot be read costs its own
    /// records alone: the open loads every other one.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_open_loads_the_scene_records_beside_a_directory_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let seed = body(json!([elem("x", 1, 1, "a1")]));
        let fx = fixture(&[("a.excalidraw", &seed), ("sub/b.excalidraw", &seed)]);
        let mut local = elem("x", 2, 2, "a1");
        local["x"] = json!(20);
        leave_dirty_scene_record(&fx, "a.excalidraw", local).await;
        // The same unwritten drawing for sub/b.excalidraw, its record in a
        // directory of its own.
        let Ok(recovery::Stored::Record(a)) =
            recovery::read(&fx.workspace, RecoveryKind::Scene, "a.excalidraw")
        else {
            panic!("the dirty record of a.excalidraw");
        };
        let b = RecoveryRecord::new(
            RecoveryKind::Scene,
            "sub/b.excalidraw".into(),
            a.authority.clone(),
            a.baseline.clone(),
            RecoveryState::Dirty,
        );
        recovery::store(&fx.workspace, &b).unwrap();
        let locked = fx.workspace.paths().editor_sessions.join("v1/scenes/sub");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&locked).is_ok();
        let restarted = Arc::new(SceneRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert!(
            restarted.get("a.excalidraw").is_some(),
            "the record the open could list is loaded"
        );
    }

    /// A watcher's event for a live drawing whose path is busy waits for the
    /// admission's deadline and keeps the fold owed, the hand edit not taken
    /// in meanwhile; the flusher's next tick, the path free, folds it.
    #[tokio::test(start_paused = true)]
    async fn a_watcher_event_on_a_busy_drawing_keeps_its_fold_for_the_next_tick() {
        let gate = PathGate::enabled();
        let fx = Fixture {
            registry: Arc::new(SceneRegistry::with_gate(Arc::clone(&gate))),
            ..fixture(&[("b.excalidraw", &body(json!([elem("x", 5, 10, "a1")])))])
        };
        let (handle, mut frames) = attach(&fx, "b.excalidraw", "w1").await;
        drain(&mut frames);
        let mut edited = elem("x", 5, 10, "a1");
        edited
            .as_object_mut()
            .unwrap()
            .insert("strokeColor".into(), "#ff0000".into());
        fx.external_write("b.excalidraw", &body(json!([edited])));
        let held = path_gate::top_level(gate.admit(
            Op::Attach,
            gate.test_generation(),
            vec!["b.excalidraw".to_owned()],
            None,
        ))
        .await
        .expect("the test holds the path");
        let start = tokio::time::Instant::now();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "b.excalidraw",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        assert_eq!(start.elapsed(), path_gate::ADMISSION_WAIT);
        assert!(drain(&mut frames).is_empty(), "nothing is folded meanwhile");
        assert!(handle.session().lock_state().fold_owed, "the fold is owed");

        drop(held);
        fx.registry.reconcile_pending(&fx.workspace).await;
        let folded = drain(&mut frames);
        assert_eq!(types(&folded), ["update"], "the next tick folds it");
        assert_eq!(folded[0]["elements"][0]["strokeColor"], "#ff0000");
        assert!(!handle.session().lock_state().fold_owed);
    }

    /// The flusher's tick over a drawing whose path is busy takes nothing
    /// and waits for nothing: the flush asked for, the scene's change and
    /// the record write owed all stay. Once the path is free, the next tick
    /// writes the drawing to its file and records it.
    #[tokio::test(start_paused = true)]
    async fn a_tick_over_a_busy_drawing_keeps_every_debt_for_the_next_tick() {
        let gate = PathGate::enabled();
        let fx = Fixture {
            registry: Arc::new(SceneRegistry::with_gate(Arc::clone(&gate))),
            ..fixture(&[("b.excalidraw", &body(json!([])))])
        };
        let (handle, _frames) = attach(&fx, "b.excalidraw", "w1").await;
        handle
            .push(vec![elem("x", 1, 5, "a1")], None, None)
            .unwrap();
        handle.session().lock_state().flush_now = true;
        let debts = || {
            let st = handle.session().lock_state();
            (
                st.flush_now,
                st.session_state.is_dirty(),
                st.recovery_pending,
            )
        };
        let on_disk = || {
            let text = fx.workspace.read_text("b.excalidraw").unwrap();
            serde_json::from_str::<Value>(&text).unwrap()["elements"].clone()
        };
        assert_eq!(
            debts(),
            (true, true, true),
            "fixture: a flush and its record write owed"
        );

        let held = gate.test_hold_key("b.excalidraw").await;
        let start = tokio::time::Instant::now();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            start.elapsed(),
            Duration::ZERO,
            "the tick waits for no busy path"
        );
        assert_eq!(debts(), (true, true, true), "every debt is kept");
        assert_eq!(on_disk(), json!([]), "nothing is written");

        drop(held);
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(on_disk()[0]["id"], "x", "the next tick writes the drawing");
        assert_eq!(
            debts(),
            (false, false, false),
            "the next tick writes and records it"
        );
    }

    /// A close at a shutdown over drawings whose paths are held past their
    /// admission's deadline does nothing to their sessions and names
    /// neither: each stays in the registry, open, its attachment live, not
    /// told `closed`, and its scene and its record as they were, and its
    /// board hears nothing from the close. What each socket tells its board
    /// at the end of its shutdown grace follows from its session: that the
    /// unwritten drawing may be lost, and nothing of the clean one. With the
    /// paths free the same close writes and closes both.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_close_over_a_busy_drawing_leaves_the_session_and_names_it_nowhere() {
        let gate = PathGate::enabled();
        let seed = body(json!([]));
        let fx = Fixture {
            registry: Arc::new(SceneRegistry::with_gate(Arc::clone(&gate))),
            ..fixture(&[("a.excalidraw", &seed), ("b.excalidraw", &seed)])
        };
        let (dirty, mut frames) = attach(&fx, "a.excalidraw", "w1").await;
        let (clean, mut clean_frames) = attach(&fx, "b.excalidraw", "w1").await;
        dirty.push(vec![elem("x", 1, 5, "a1")], None, None).unwrap();
        dirty.session().persist_recovery(&fx.workspace).await;
        let record = fx
            .workspace
            .paths()
            .editor_sessions
            .join("v1/scenes/a.excalidraw.json");
        let recorded = std::fs::read(&record).expect("fixture: the scene is recorded");
        drain(&mut frames);
        drain(&mut clean_frames);
        let on_disk = |path: &str| {
            let text = fx.workspace.read_text(path).unwrap();
            serde_json::from_str::<Value>(&text).unwrap()["elements"].clone()
        };

        let held = (
            gate.test_hold_key("a.excalidraw").await,
            gate.test_hold_key("b.excalidraw").await,
        );
        let start = tokio::time::Instant::now();
        let closed = fx
            .registry
            .close_all_at_shutdown(Some(&fx.workspace), &fx.self_writes, StopKind::Exit)
            .await;
        assert_eq!(start.elapsed(), path_gate::ADMISSION_WAIT * 2);
        assert_eq!(
            closed,
            ClosedSessions::default(),
            "the close names neither drawing"
        );
        assert_eq!(
            (drain(&mut frames), drain(&mut clean_frames)),
            (Vec::<Value>::new(), Vec::<Value>::new()),
            "neither board hears a frame from the close"
        );
        for (path, handle) in [("a.excalidraw", &dirty), ("b.excalidraw", &clean)] {
            let live = handle.session();
            assert!(
                fx.registry
                    .get(path)
                    .is_some_and(|found| Arc::ptr_eq(&found, live)),
                "{path}: the session stays open in the registry"
            );
            assert!(
                live.lock_state().attaches.contains_key(&handle.attach_id()),
                "{path}: its attachment is live"
            );
            assert!(!handle.told_closed(), "{path}: not told `closed`");
        }
        assert!(dirty.session().lock_state().session_state.is_dirty());
        assert!(!clean.session().lock_state().session_state.is_dirty());
        assert_eq!(std::fs::read(&record).unwrap(), recorded, "its record");
        assert_eq!(on_disk("a.excalidraw"), json!([]));
        assert_eq!(
            (
                dirty.unconfirmed_at_shutdown(StopKind::Exit),
                clean.unconfirmed_at_shutdown(StopKind::Exit),
            ),
            (Some(flush_error_frame(UNCONFIRMED_AT_SHUTDOWN_ERROR)), None),
            "what each socket tells its board at the end of its grace"
        );

        drop(held);
        let closed = fx
            .registry
            .close_all_at_shutdown(Some(&fx.workspace), &fx.self_writes, StopKind::Exit)
            .await;
        assert_eq!(closed, ClosedSessions::default());
        assert!(fx.registry.get("a.excalidraw").is_none());
        assert!(fx.registry.get("b.excalidraw").is_none());
        assert_eq!(on_disk("a.excalidraw")[0]["id"], "x");
    }

    /// A move's hold on a drawing: its flag, the mark the write turns it into,
    /// the token that alone takes it back, and what the flusher's tick, the
    /// reaper, a watcher's report and an attach leave of a drawing a move
    /// holds.
    mod move_hold {
        use super::*;

        const PATH: &str = "b.excalidraw";

        /// `work`, within ten seconds of the real clock.
        pub(super) async fn bounded<T>(work: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(10), work)
                .await
                .expect("the work ends within ten seconds")
        }

        /// The frame types `rx` holds now, in order.
        pub(super) fn kinds(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
            drain(rx)
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or("").to_string())
                .collect()
        }

        /// The frame types `rx` holds now, in order, a flush that reports a
        /// write that did not reach the disk named `flush error`.
        fn heard(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
            drain(rx)
                .iter()
                .map(|frame| match frame["type"].as_str() {
                    Some("flush") if frame["error"].is_string() => "flush error".to_string(),
                    kind => kind.unwrap_or("").to_string(),
                })
                .collect()
        }

        /// What `canvas`'s push of an element `id` answers, as its Debug form.
        pub(super) fn push(canvas: &SceneAttachHandle, id: &str) -> String {
            format!("{:?}", canvas.push(vec![elem(id, 1, 1, "a1")], None, None))
        }

        /// The name of the state `session` is in.
        fn state_word(session: &SceneSession) -> &'static str {
            match &session.lock_state().session_state {
                SessionState::Clean => "clean",
                SessionState::Dirty { .. } => "dirty",
                SessionState::Observing {
                    dirty_since: Some(_),
                    ..
                } => "dirty, observing",
                SessionState::Observing { .. } => "clean, observing",
                SessionState::Conflicted(_) => "conflicted",
                SessionState::Removed => "removed",
            }
        }

        /// `session`'s scene in its file form, its version and the name of its
        /// state.
        pub(super) fn image_of(session: &SceneSession) -> (String, u64, &'static str) {
            let (scene, version) = {
                let st = session.lock_state();
                (st.scene.serialize_file(), st.version)
            };
            (scene, version, state_word(session))
        }

        /// Whether `session`'s scene holds element `id`.
        fn holds(session: &SceneSession, id: &str) -> bool {
            session.lock_state().scene.element(id).is_some()
        }

        /// Whether the file at `path` holds element `id`.
        fn file_holds(fx: &Fixture, path: &str, id: &str) -> bool {
            fx.workspace
                .read_text(path)
                .is_ok_and(|text| text.contains(&format!("\"{id}\"")))
        }

        /// A move's hold on `session`, as its Debug form.
        pub(super) fn hold_of(session: &SceneSession) -> String {
            format!("{:?}", session.lock_state().move_state)
        }

        /// Whether `session`'s io lock is free, and how many keys of `fx`'s
        /// gate are in use, now.
        fn let_go(fx: &Fixture, session: &SceneSession) -> (bool, usize) {
            (
                session.test_io_lock().try_lock().is_ok(),
                fx.registry.gate.test_keys_in_use(),
            )
        }

        /// A move of `path` of the test's own, admitted as the seams admit
        /// theirs.
        async fn own_move(fx: &Fixture, path: &str) -> Lease {
            path_gate::top_level(fx.registry.gate.admit(
                Op::Move,
                fx.registry.gate.test_generation(),
                vec![path.to_owned()],
                None,
            ))
            .await
            .expect("the test's move is admitted")
        }

        /// The drawing at `path` prepared for a move: the flag's token.
        async fn prepared(fx: &Fixture, path: &str) -> Leaving {
            bounded(fx.registry.test_prepare_for_move(path))
                .await
                .expect("the preparation is not refused")
                .expect("a live drawing is at the path")
        }

        /// The drawing at `path` prepared under `lease`: the flag's token.
        fn prepare(fx: &Fixture, path: &str, lease: &Lease) -> Leaving {
            fx.registry
                .prepare_for_move(path, lease)
                .expect("the preparation is not refused")
                .expect("a live drawing is at the path")
        }

        /// The drawing at `path` written for a move, the write's io lock let
        /// go: the mark's token.
        async fn marked(fx: &Fixture, path: &str) -> Leaving {
            let (MoveWrite::Marked(io), Some(leaving)) = bounded(fx.registry.test_write_for_move(
                path,
                &fx.workspace,
                &fx.self_writes,
            ))
            .await
            else {
                panic!("the move's write marks the drawing at {path}");
            };
            drop(io);
            leaving
        }

        /// A move's write, by its name.
        fn written(answer: Result<MoveWrite, ChanError>) -> String {
            match answer {
                Ok(MoveWrite::Nothing) => "nothing".to_string(),
                Ok(MoveWrite::Unwritten) => "unwritten".to_string(),
                Ok(MoveWrite::Marked(_)) => "marked".to_string(),
                Err(ChanError::Io(text)) => format!("io: {text}"),
                Err(other) => format!("{other:?}"),
            }
        }

        /// The move's write of the drawing `leaving` prepared, under `lease`,
        /// by its name: a mark's io lock is let go with the answer.
        async fn write(fx: &Fixture, leaving: &Leaving, lease: &Lease) -> String {
            written(
                bounded(
                    fx.registry
                        .write_for_move(leaving, &fx.workspace, &fx.self_writes, lease),
                )
                .await,
            )
        }

        /// A move's flag refuses a canvas's push `moving` and changes nothing
        /// else of the drawing: its scene, version and state, its removal, its
        /// file and its canvases are as they were. The flag's token settled
        /// with `true` frees the flag, removes nothing and tells the canvases
        /// nothing; prepared again and the token dropped, the next push is
        /// taken. A hold has one owner: a second preparation of a flagged
        /// drawing is refused busy, the first token's flag standing, and a
        /// hold another owner set, a flag or a mark, is left as it is by a
        /// token's drop and by its settle with either answer, the token owning
        /// no mark there.
        #[tokio::test]
        async fn a_flag_refuses_a_push_and_changes_nothing_else_and_a_hold_has_one_owner() {
            let fx = fixture(&[(PATH, &body(json!([])))]);
            let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
            let session = Arc::clone(canvas.session());
            assert_eq!(
                push(&canvas, "drawn"),
                "Ok(())",
                "fixture: a confirmed element"
            );
            drain(&mut frames);
            let before = image_of(&session);
            let leaving = prepared(&fx, PATH).await;
            let flagged = (
                push(&canvas, "y"),
                image_of(&session),
                session.is_removed(),
                file_holds(&fx, PATH, "drawn"),
                kinds(&mut frames),
            );
            leaving.settle(true);
            let settled = (hold_of(&session), image_of(&session), kinds(&mut frames));
            drop(prepared(&fx, PATH).await);
            let next = push(&canvas, "z");
            assert_eq!(
                (flagged, settled, next),
                (
                    (
                        "Err(Moving)".to_string(),
                        before.clone(),
                        false,
                        false,
                        Vec::<String>::new()
                    ),
                    ("None".to_string(), before, Vec::<String>::new()),
                    "Ok(())".to_string()
                ),
                "((a push while flagged, the drawing, removed, the file holds the element, the \
                 frames), (the hold, the drawing, the frames) once the token is settled with \
                 true, a push once a second token is dropped)"
            );

            drain(&mut frames);
            let image = image_of(&session);
            let first = prepared(&fx, PATH).await;
            let flag = format!("{:?}", Some(MoveState::Flagged { owner: first.owner }));
            let second = bounded(fx.registry.test_prepare_for_move(PATH)).await;
            let refused = (
                matches!(second, Err(Refused::Busy)),
                hold_of(&session) == flag,
            );
            drop(second);
            drop(first);
            let mut ends = Vec::new();
            for other in ["flag", "mark"] {
                for end in ["drop", "settle false", "settle true"] {
                    let leaving = prepared(&fx, PATH).await;
                    let owner = leaving.owner + 1;
                    let held = if other == "flag" {
                        MoveState::Flagged { owner }
                    } else {
                        MoveState::Marked {
                            owner,
                            left: SessionState::Clean,
                        }
                    };
                    let set = format!("{:?}", Some(&held));
                    session.lock_state().move_state = Some(held);
                    let owns = leaving.owns_mark();
                    match end {
                        "drop" => drop(leaving),
                        "settle false" => leaving.settle(false),
                        _ => leaving.settle(true),
                    }
                    ends.push((
                        other,
                        end,
                        owns,
                        hold_of(&session) == set,
                        image_of(&session),
                        kinds(&mut frames),
                    ));
                    session.lock_state().move_state = None;
                }
            }
            let left = |other, end| (other, end, false, true, image.clone(), Vec::<String>::new());
            assert_eq!(
                (refused, ends),
                (
                    (true, true),
                    vec![
                        left("flag", "drop"),
                        left("flag", "settle false"),
                        left("flag", "settle true"),
                        left("mark", "drop"),
                        left("mark", "settle false"),
                        left("mark", "settle true"),
                    ]
                ),
                "((a second preparation busy, the first flag standing), per hold another owner \
                 set and per end of a token: (the token owns a mark, the hold left as it was, \
                 the drawing, the frames))"
            );
        }

        /// A move's write turns its token's flag into its mark: the drawing's
        /// scene is in its file, the drawing is held as removed and refuses a
        /// push `moving`. The token alone keeps the mark: with the write's io
        /// lock let go, nothing of the gate is held and the io lock is free,
        /// and the drawing is still marked. The token settled with `false`, or
        /// dropped, puts the drawing back as it was, its canvases told nothing,
        /// and the next push is taken; settled with `true`, the drawing is
        /// removed, its canvases are told so, and a push is refused `removed`.
        /// A token dropped, or settled with `true`, on a thread of its own with
        /// no runtime ends the same.
        ///
        /// A write that refuses leaves its token's flag, and a write whose
        /// token does not hold the drawing is the error. A drawing in a
        /// conflict is refused before any lock, its canvases told nothing, and
        /// one whose write of its file fails is refused after its round, its
        /// canvases told of the failed write: a push is still refused
        /// `moving`, and once the token is dropped a push is answered as with
        /// no move near it. A drawing closed before its write takes nothing
        /// before any lock: its file still lacks its element, its flag stands
        /// and goes once the token is dropped. A drawing whose flag went from
        /// behind its token is the error, neither removed nor held, and the
        /// token owns no mark. A drawing removed before its preparation is
        /// flagged all the same, its push refused `moving` before its write
        /// and after it; its write takes nothing of it, and its token settled
        /// with `true` leaves it removed as it was, its canvases told nothing
        /// more. Once each write has answered and the test's lease is let go,
        /// the drawing's io lock is free and no key is in use.
        #[tokio::test]
        async fn the_write_turns_the_flag_into_the_mark_and_a_write_that_refuses_leaves_the_flag() {
            fn send_sync_static<T: Send + Sync + 'static>() {}
            fn send<T: Send>() {}
            send_sync_static::<Leaving>();
            send::<MoveIo>();
            let mut arms = Vec::new();
            let mut expected = Vec::new();
            for end in [
                "settle false",
                "drop",
                "settle true",
                "drop on a thread",
                "settle true on a thread",
            ] {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                assert_eq!(
                    push(&canvas, "drawn"),
                    "Ok(())",
                    "fixture: a confirmed element"
                );
                let (MoveWrite::Marked(io), Some(leaving)) = bounded(
                    fx.registry
                        .test_write_for_move(PATH, &fx.workspace, &fx.self_writes),
                )
                .await
                else {
                    panic!("the move's write marks the drawing");
                };
                let marked = (
                    session.is_removed(),
                    leaving.owns_mark(),
                    file_holds(&fx, PATH, "drawn"),
                    push(&canvas, "y"),
                );
                drop(io);
                let gate = &fx.registry.gate;
                let let_go = (
                    gate.test_users(PATH),
                    gate.test_keys_in_use(),
                    session.test_io_lock().try_lock().is_ok(),
                    leaving.owns_mark(),
                    push(&canvas, "y"),
                );
                drain(&mut frames);
                match end {
                    "settle false" => leaving.settle(false),
                    "drop" => drop(leaving),
                    "settle true" => leaving.settle(true),
                    "drop on a thread" => std::thread::spawn(move || drop(leaving))
                        .join()
                        .expect("the token drops on its thread"),
                    _ => std::thread::spawn(move || leaving.settle(true))
                        .join()
                        .expect("the token settles on its thread"),
                }
                arms.push((
                    end,
                    marked,
                    let_go,
                    state_word(&session),
                    kinds(&mut frames),
                    push(&canvas, "z"),
                ));
                let gone = end.starts_with("settle true");
                expected.push((
                    end,
                    (true, true, true, "Err(Moving)".to_string()),
                    (0, 0, true, true, "Err(Moving)".to_string()),
                    if gone { "removed" } else { "clean" },
                    if gone {
                        vec!["removed".to_string()]
                    } else {
                        Vec::new()
                    },
                    if gone { "Err(Removed)" } else { "Ok(())" }.to_string(),
                ));
            }
            assert_eq!(
                arms, expected,
                "(the token's end, (removed, the token owns the mark, the file holds the element, \
                 a push) once written, (the path's key's users, the keys in use, the io lock \
                 free, the token owns the mark, a push) with the write's io lock let go, the \
                 state, the frames, a push) once the token ended"
            );

            let conflict = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                assert_eq!(push(&canvas, "drawn"), "Ok(())", "fixture: an element");
                let stat = fx.workspace.stat(PATH).unwrap();
                session.test_force_conflict(body(json!([elem("theirs", 1, 1, "a2")])), &stat);
                let lease = own_move(&fx, PATH).await;
                let leaving = prepare(&fx, PATH, &lease);
                drain(&mut frames);
                let answer = write(&fx, &leaving, &lease).await;
                let told = heard(&mut frames);
                drop(lease);
                let freed = let_go(&fx, &session);
                let pushed = push(&canvas, "y");
                drop(leaving);
                (answer, told, freed, pushed, push(&canvas, "z"))
            };
            let failed = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                assert_eq!(push(&canvas, "drawn"), "Ok(())", "fixture: an element");
                let file = fx.root.path().join(PATH);
                let writable = std::fs::metadata(&file).unwrap().permissions();
                let mut readonly = writable.clone();
                readonly.set_readonly(true);
                std::fs::set_permissions(&file, readonly).unwrap();
                let lease = own_move(&fx, PATH).await;
                let leaving = prepare(&fx, PATH, &lease);
                drain(&mut frames);
                let answer = write(&fx, &leaving, &lease).await;
                let told = heard(&mut frames);
                drop(lease);
                let freed = let_go(&fx, &session);
                let pushed = push(&canvas, "y");
                drop(leaving);
                std::fs::set_permissions(&file, writable).unwrap();
                (answer, told, freed, pushed, push(&canvas, "z"))
            };
            let closed = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, _frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                assert_eq!(push(&canvas, "drawn"), "Ok(())", "fixture: an element");
                let lease = own_move(&fx, PATH).await;
                let leaving = prepare(&fx, PATH, &lease);
                let owner = leaving.owner;
                let flag = format!("{:?}", Some(MoveState::Flagged { owner }));
                session.closed.store(true, Ordering::SeqCst);
                let answer = write(&fx, &leaving, &lease).await;
                drop(lease);
                let freed = let_go(&fx, &session);
                let left = (file_holds(&fx, PATH, "drawn"), hold_of(&session) == flag);
                drop(leaving);
                (answer, freed, left, hold_of(&session))
            };
            let freed = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, _frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                let lease = own_move(&fx, PATH).await;
                let leaving = prepare(&fx, PATH, &lease);
                session.lock_state().move_state = None;
                let owns = leaving.owns_mark();
                let answer = write(&fx, &leaving, &lease).await;
                drop(lease);
                let freed = let_go(&fx, &session);
                let after = (session.is_removed(), session.lock_state().held_by_move());
                drop(leaving);
                (owns, answer, freed, after)
            };
            let removed = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                drain(&mut frames);
                std::fs::remove_file(fx.root.path().join(PATH)).unwrap();
                session.mark_removed();
                let told = kinds(&mut frames);
                let lease = own_move(&fx, PATH).await;
                let Ok(Some(leaving)) = fx.registry.prepare_for_move(PATH, &lease) else {
                    panic!("a removed drawing is prepared for a move, and has a token");
                };
                let pushed = push(&canvas, "y");
                let answer = write(&fx, &leaving, &lease).await;
                drop(lease);
                let freed = let_go(&fx, &session);
                let pushed_after = push(&canvas, "y");
                let owns = leaving.owns_mark();
                leaving.settle(true);
                (
                    told,
                    pushed,
                    answer,
                    freed,
                    pushed_after,
                    owns,
                    state_word(&session),
                    kinds(&mut frames),
                    push(&canvas, "z"),
                )
            };
            let refused = |answer: &str, told: &[&str]| {
                (
                    answer.to_string(),
                    told.iter().map(|kind| kind.to_string()).collect::<Vec<_>>(),
                    (true, 0),
                    "Err(Moving)".to_string(),
                    "Ok(())".to_string(),
                )
            };
            assert_eq!(
                (conflict, failed, closed, freed, removed),
                (
                    refused("unwritten", &[]),
                    refused("unwritten", &["flush error"]),
                    (
                        "nothing".to_string(),
                        (true, 0),
                        (false, true),
                        "None".to_string()
                    ),
                    (
                        false,
                        "io: the move does not hold the session".to_string(),
                        (true, 0),
                        (false, false)
                    ),
                    (
                        vec!["removed".to_string()],
                        "Err(Moving)".to_string(),
                        "nothing".to_string(),
                        (true, 0),
                        "Err(Moving)".to_string(),
                        false,
                        "removed",
                        Vec::<String>::new(),
                        "Err(Removed)".to_string()
                    ),
                ),
                "((the write, the frames it fanned, (the io lock free, the keys in use) once it \
                 answered and the lease went, a push, a push once the token is dropped) in a \
                 conflict and with its file's write failing, (the write, (the io lock free, the \
                 keys in use), (the file holds the element, the flag standing), the hold once \
                 the token is dropped) for a drawing closed before its write, (the token owns a \
                 mark, the write, (the io lock free, the keys in use), (removed, held)) with the \
                 flag gone from behind the token, (the frames of the removal, a push, the write, \
                 (the io lock free, the keys in use), a push, the token owns a mark, the state, \
                 the frames, a push) once settled with true, for a drawing removed before its \
                 preparation)"
            );
        }

        /// The flusher's tick leaves a drawing a move holds as it is, its debt
        /// kept for a tick once the hold has ended. Flagged, a drawing with an
        /// element its file lacks and a flush asked for is not written and the
        /// flush stays asked for; marked, a record asked for stays due; no key
        /// is in use either way. Once the hold ends, one tick does what was
        /// owed.
        #[tokio::test]
        async fn the_tick_leaves_a_held_drawing_and_meets_its_debt_once_the_hold_ends() {
            let flag_arm = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, _frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                assert_eq!(push(&canvas, "drawn"), "Ok(())", "fixture: an element");
                session.lock_state().flush_now = true;
                let leaving = prepared(&fx, PATH).await;
                let keys = fx.registry.gate.test_keys_in_use();
                bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
                let held = (
                    keys,
                    file_holds(&fx, PATH, "drawn"),
                    session.lock_state().flush_now,
                );
                drop(leaving);
                bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
                let flush_now = session.lock_state().flush_now;
                (held, (file_holds(&fx, PATH, "drawn"), flush_now))
            };
            let mark_arm = {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, _frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                let leaving = marked(&fx, PATH).await;
                let keys = fx.registry.gate.test_keys_in_use();
                let due = session.lock_state().recovery_pending;
                session.test_mark_record_pending();
                bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
                let held = (keys, due, session.lock_state().recovery_pending);
                leaving.settle(false);
                bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
                let due = session.lock_state().recovery_pending;
                (held, due)
            };
            assert_eq!(
                (flag_arm, mark_arm),
                (((0, false, true), (true, false)), ((0, false, true), false)),
                "(((the keys in use, the file holds the element and the flush asked for after a \
                 tick) while flagged, (the file holds the element, the flush asked for) after a \
                 tick once the token is dropped), ((the keys in use, \
                 the record due after the write, the record asked for and due after a tick) \
                 while marked, the record due after a tick once the token is settled))"
            );
        }

        /// The reaper leaves a drawing a move holds open, though it is detached
        /// past its grace, owes no record, its io lock and record lock are free
        /// and no key is in use; once the hold has ended and the drawing owes
        /// nothing, the next pass closes it. Flagged and marked alike: a mark
        /// taken back leaves its record due until a tick's record write.
        #[tokio::test]
        async fn the_reaper_leaves_a_held_drawing_and_closes_it_once_the_hold_ends() {
            let mut arms = Vec::new();
            for hold in ["flag", "mark"] {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, _frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                drop(canvas);
                let leaving = if hold == "flag" {
                    prepared(&fx, PATH).await
                } else {
                    marked(&fx, PATH).await
                };
                backdate_detach(&session);
                let owes = (
                    session.attach_count(),
                    session.lock_state().recovery_pending,
                    session.test_io_lock().try_lock().is_ok(),
                    session.record_lock.try_lock().is_ok(),
                    fx.registry.gate.test_keys_in_use(),
                );
                fx.registry.reap_pass();
                let spared = (
                    session.closed.load(Ordering::SeqCst),
                    fx.registry
                        .get(PATH)
                        .is_some_and(|live| Arc::ptr_eq(&live, &session)),
                );
                leaving.settle(false);
                bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
                let owed = session.lock_state().recovery_pending;
                fx.registry.reap_pass();
                arms.push((hold, owes, spared, owed, fx.registry.get(PATH).is_none()));
            }
            assert_eq!(
                arms,
                [
                    (
                        "flag",
                        (0, false, true, true, 0),
                        (false, true),
                        false,
                        true
                    ),
                    (
                        "mark",
                        (0, false, true, true, 0),
                        (false, true),
                        false,
                        true
                    ),
                ],
                "(the hold, (the canvases attached, the record due, the io lock free, the \
                 record lock free, the keys in use), (closed, in the registry) after a pass, the \
                 record due once the hold ended and a tick ran, closed by the next pass)"
            );
        }

        /// A watcher's report of another program's write leaves a drawing a
        /// move holds as it is: its scene unchanged, nothing fanned and its
        /// fold owed; marked, it stays removed and the token's. The hold taken
        /// back, the flusher's next reconcile takes the write in. A clean
        /// drawing removed before it was flagged, whose file another program
        /// wrote back, is left the registry's, open and removed, nothing fanned
        /// and its fold owed; the hold taken back, the next reconcile folds the
        /// file in, the drawing clean with the file's scene, as for any removed
        /// drawing whose file is back. No key is in use at any report.
        #[tokio::test]
        async fn a_watchers_report_leaves_a_held_drawing_and_its_fold_stays_owed() {
            let mut arms = Vec::new();
            for hold in ["flag", "mark"] {
                let fx = fixture(&[(PATH, &body(json!([elem("x", 1, 1, "a1")])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                let leaving = if hold == "flag" {
                    prepared(&fx, PATH).await
                } else {
                    marked(&fx, PATH).await
                };
                drain(&mut frames);
                let keys = fx.registry.gate.test_keys_in_use();
                fx.external_write(PATH, &body(json!([elem("theirs", 1, 1, "a2")])));
                bounded(fx.registry.reconcile_event(&fx.workspace, modified(PATH))).await;
                let fold_owed = session.lock_state().fold_owed;
                let left = (
                    keys,
                    holds(&session, "theirs"),
                    kinds(&mut frames),
                    fold_owed,
                    session.is_removed(),
                    leaving.owns_mark(),
                );
                leaving.settle(false);
                bounded(fx.registry.reconcile_pending(&fx.workspace)).await;
                arms.push((hold, left, holds(&session, "theirs")));
            }
            let removed = {
                let fx = fixture(&[(PATH, &body(json!([elem("x", 1, 1, "a1")])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                std::fs::remove_file(fx.root.path().join(PATH)).unwrap();
                session.mark_removed();
                fx.external_write(PATH, &body(json!([elem("theirs", 1, 1, "a2")])));
                let leaving = prepared(&fx, PATH).await;
                drain(&mut frames);
                let keys = fx.registry.gate.test_keys_in_use();
                bounded(fx.registry.reconcile_event(&fx.workspace, modified(PATH))).await;
                let left = (
                    keys,
                    fx.registry
                        .get(PATH)
                        .is_some_and(|live| Arc::ptr_eq(&live, &session)),
                    session.closed.load(Ordering::SeqCst),
                    session.is_removed(),
                    session.lock_state().fold_owed,
                    kinds(&mut frames),
                );
                drop(leaving);
                bounded(fx.registry.reconcile_pending(&fx.workspace)).await;
                (
                    left,
                    (
                        fx.registry
                            .get(PATH)
                            .is_some_and(|live| Arc::ptr_eq(&live, &session)),
                        session.is_removed(),
                        state_word(&session),
                        holds(&session, "theirs"),
                    ),
                )
            };
            assert_eq!(
                (arms, removed),
                (
                    vec![
                        (
                            "flag",
                            (0, false, Vec::<String>::new(), true, false, false),
                            true
                        ),
                        (
                            "mark",
                            (0, false, Vec::<String>::new(), true, true, true),
                            true
                        ),
                    ],
                    (
                        (0, true, false, true, true, Vec::<String>::new()),
                        (true, false, "clean", true)
                    )
                ),
                "(per hold (the hold, (the keys in use, the scene holds the other program's \
                 element, the frames, the fold owed, removed, the token owns a mark) after the \
                 report, the scene holds it after a reconcile once the hold ended), ((the keys \
                 in use, the registry's, closed, removed, the fold owed, the frames) after the \
                 report, (the registry's, removed, the state, the scene holds the file's \
                 element) after a reconcile once the hold ended) for a flagged drawing removed \
                 before its file came back)"
            );
        }

        /// An attach of a drawing a move holds answers busy, flagged and marked
        /// alike, with no key of its path in use: nothing is registered, the
        /// drawing stays the registry's and held, and its canvases hear
        /// nothing. The hold taken back, an attach is answered with its
        /// snapshot.
        #[tokio::test]
        async fn an_attach_of_a_held_drawing_answers_busy() {
            let mut arms = Vec::new();
            for hold in ["flag", "mark"] {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                let leaving = if hold == "flag" {
                    prepared(&fx, PATH).await
                } else {
                    marked(&fx, PATH).await
                };
                drain(&mut frames);
                let keys = fx.registry.gate.test_keys_in_use();
                let attached = bounded(fx.registry.attach(&fx.workspace, PATH, "w2")).await;
                let left = (
                    keys,
                    attached.as_ref().err().map(|error| format!("{error:?}")),
                    session.attach_count(),
                    fx.registry
                        .get(PATH)
                        .is_some_and(|live| Arc::ptr_eq(&live, &session)),
                    session.lock_state().held_by_move(),
                    kinds(&mut frames),
                );
                drop(attached);
                leaving.settle(false);
                let (_again, mut again_frames) = attach(&fx, PATH, "w3").await;
                arms.push((hold, left, kinds(&mut again_frames)));
            }
            let busy = (
                0,
                Some("Busy".to_string()),
                1,
                true,
                true,
                Vec::<String>::new(),
            );
            assert_eq!(
                arms,
                [
                    ("flag", busy.clone(), vec!["snapshot".to_string()]),
                    ("mark", busy, vec!["snapshot".to_string()]),
                ],
                "(the hold, (the keys in use, the attach's error, the attachments, the \
                 registry's drawing, held, the frames), the frames of an attach once the hold \
                 ended)"
            );
        }

        /// A token whose hold went from behind it owns nothing of the hold a
        /// later token set. With a drawing's flag freed behind its first token
        /// and the drawing prepared again, the two tokens' owners differ; the
        /// first token's write is the error and leaves the second's flag, as
        /// does the first token settled with `true`, or dropped. The second
        /// token's write marks the drawing, a stale token made the same way
        /// and dropped leaves that mark, and the second token dropped puts the
        /// drawing back.
        #[tokio::test]
        async fn a_stale_token_neither_marks_nor_takes_back_a_later_tokens_hold() {
            let mut runs = Vec::new();
            for end in ["settle true", "drop"] {
                let fx = fixture(&[(PATH, &body(json!([])))]);
                let (canvas, mut frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                drain(&mut frames);
                let before = image_of(&session);
                let lease = own_move(&fx, PATH).await;
                let first = prepare(&fx, PATH, &lease);
                session.lock_state().move_state = None;
                let second = prepare(&fx, PATH, &lease);
                let owners_differ = first.owner != second.owner;
                let stale_write = write(&fx, &first, &lease).await;
                let after_write = (push(&canvas, "y"), session.is_removed(), second.owns_mark());
                match end {
                    "settle true" => first.settle(true),
                    _ => drop(first),
                }
                let after_end = (
                    push(&canvas, "y"),
                    image_of(&session) == before,
                    kinds(&mut frames),
                );
                let written_second = bounded(fx.registry.write_for_move(
                    &second,
                    &fx.workspace,
                    &fx.self_writes,
                    &lease,
                ))
                .await;
                let marked = matches!(written_second, Ok(MoveWrite::Marked(_)));
                let mark = session.lock_state().move_state.take();
                let stale = prepare(&fx, PATH, &lease);
                session.lock_state().move_state = mark;
                drop(stale);
                let kept = (second.owns_mark(), session.is_removed());
                drop(written_second);
                drop(second);
                drop(lease);
                runs.push((
                    end,
                    owners_differ,
                    stale_write,
                    after_write,
                    after_end,
                    marked,
                    kept,
                    state_word(&session),
                    push(&canvas, "z"),
                ));
            }
            let run = |end| {
                (
                    end,
                    true,
                    "io: the move does not hold the session".to_string(),
                    ("Err(Moving)".to_string(), false, false),
                    ("Err(Moving)".to_string(), true, Vec::<String>::new()),
                    true,
                    (true, true),
                    "clean",
                    "Ok(())".to_string(),
                )
            };
            assert_eq!(
                runs,
                [run("settle true"), run("drop")],
                "(the first token's end, the owners differ, the first token's write, (a push, \
                 removed, the second owns a mark) after it, (a push, the drawing as it was, the \
                 frames) after the first token's end, the second token's write marks, (the \
                 second owns the mark, removed) after a stale token's drop, the state and a \
                 push once the second token is dropped)"
            );
        }

        /// A preparation, or a write, under a lease that does not cover the
        /// drawing's path is refused before it takes anything: the
        /// preparation sets no flag, so a push is taken; the write sets no
        /// mark and leaves the token's flag, so a push is refused `moving`.
        #[tokio::test]
        async fn a_lease_that_does_not_cover_the_path_is_refused() {
            let fx = fixture(&[(PATH, &body(json!([]))), ("c.excalidraw", &body(json!([])))]);
            let (canvas, _frames) = attach(&fx, PATH, "w1").await;
            let session = Arc::clone(canvas.session());
            let other = own_move(&fx, "c.excalidraw").await;
            let prepared_under_other = match fx.registry.prepare_for_move(PATH, &other) {
                Err(Refused::Failed(ChanError::Io(text))) => format!("failed: {text}"),
                Err(Refused::Failed(error)) => format!("failed: {error:?}"),
                Err(Refused::Busy) => "busy".to_string(),
                Err(Refused::Held(_)) => "held".to_string(),
                Ok(Some(_)) => "flagged".to_string(),
                Ok(None) => "nothing".to_string(),
            };
            let after_preparation = (hold_of(&session), push(&canvas, "y"));
            let lease = own_move(&fx, PATH).await;
            let leaving = prepare(&fx, PATH, &lease);
            let written_under_other = write(&fx, &leaving, &other).await;
            let held = session.lock_state().held_by_move();
            let after_write = (
                session.is_removed(),
                leaving.owns_mark(),
                held,
                push(&canvas, "z"),
            );
            drop(leaving);
            drop(lease);
            drop(other);
            assert_eq!(
                (
                    prepared_under_other,
                    after_preparation,
                    written_under_other,
                    after_write
                ),
                (
                    "failed: the lease held does not cover the path".to_string(),
                    ("None".to_string(), "Ok(())".to_string()),
                    "io: the lease held does not cover the path".to_string(),
                    (false, false, true, "Err(Moving)".to_string())
                ),
                "(the preparation under another path's lease, (the hold, a push) after it, a \
                 token's write under that lease, (removed, the token owns a mark, held, a push) \
                 after it)"
            );
        }

        /// The move's own write of a flagged drawing whose file another
        /// program changed ends where a plain flush of the same drawing ends,
        /// with no look at the move's hold in its way: a drawing with an
        /// element its file lacks, whose file another program wrote with an
        /// element of its own and which has held that change past the
        /// corroboration window, takes the file in as it writes, and ends
        /// clean, both elements in its scene and its file, once the move's
        /// mark is taken back.
        #[tokio::test]
        async fn the_moves_write_of_a_flagged_drawing_folds_a_changed_file_as_a_plain_flush_does() {
            let mut ends = Vec::new();
            for moved in [false, true] {
                let fx = fixture(&[(PATH, &body(json!([elem("x", 1, 1, "a1")])))]);
                let (canvas, _frames) = attach(&fx, PATH, "w1").await;
                let session = Arc::clone(canvas.session());
                assert_eq!(
                    format!(
                        "{:?}",
                        canvas.push(vec![elem("mine", 1, 1, "a2")], None, None)
                    ),
                    "Ok(())",
                    "fixture: an element"
                );
                fx.external_write(
                    PATH,
                    &body(json!([elem("x", 1, 1, "a1"), elem("theirs", 1, 1, "a3")])),
                );
                bounded(fx.registry.reconcile_event(&fx.workspace, modified(PATH))).await;
                backdate_pending_fold(&session);
                let observed = state_word(&session);
                let lease = own_move(&fx, PATH).await;
                let answer = if moved {
                    let leaving = prepare(&fx, PATH, &lease);
                    let answer = write(&fx, &leaving, &lease).await;
                    drop(leaving);
                    answer
                } else {
                    let unwritten = bounded(fx.registry.flush_path(
                        PATH,
                        &fx.workspace,
                        &fx.self_writes,
                        &lease,
                    ))
                    .await
                    .expect("the test's lease covers the path");
                    format!("unwritten: {unwritten}")
                };
                drop(lease);
                ends.push((
                    moved,
                    observed,
                    answer,
                    (
                        holds(&session, "mine"),
                        holds(&session, "theirs"),
                        state_word(&session),
                    ),
                    (
                        file_holds(&fx, PATH, "mine"),
                        file_holds(&fx, PATH, "theirs"),
                    ),
                ));
            }
            assert_eq!(
                ends,
                [
                    (
                        false,
                        "dirty, observing",
                        "unwritten: false".to_string(),
                        (true, true, "clean"),
                        (true, true)
                    ),
                    (
                        true,
                        "dirty, observing",
                        "marked".to_string(),
                        (true, true, "clean"),
                        (true, true)
                    ),
                ],
                "(written through a move, the state before, the write's answer, (the scene \
                 holds its element, the other program's, the state) after it, (the file holds \
                 the drawing's element, the other program's))"
            );
        }
    }

    /// A delete's hold on drawings ([`SceneRegistry::hold_delete`]): the flag
    /// it shares with a move's preparation, the io lock beside it, and its
    /// settle once the file has gone ([`DeleteHold::retire_removed`]).
    mod delete_hold {
        use super::move_hold::{bounded, hold_of, image_of, kinds, push};
        use super::*;

        /// A delete of `paths` of the test's own, admitted as the seams admit
        /// theirs.
        async fn own_delete(fx: &Fixture, paths: &[&str]) -> Lease {
            path_gate::top_level(fx.registry.gate.admit(
                Op::Delete,
                fx.registry.gate.test_generation(),
                owned(paths),
                None,
            ))
            .await
            .expect("the test's delete is admitted")
        }

        /// `paths` as a hold takes them.
        fn owned(paths: &[&str]) -> Vec<String> {
            paths.iter().map(|path| path.to_string()).collect()
        }

        /// Whether `session` holds the conflict over its file's removal.
        fn in_removal_conflict(session: &SceneSession) -> bool {
            matches!(
                &session.lock_state().session_state,
                SessionState::Conflicted(conflict)
                    if conflict.disk_version == content_hash(REMOVED_DISK_MARKER)
                        && conflict.disk_mtime_ns.is_none()
            )
        }

        /// A delete's settle of the drawings it holds goes by what each holds
        /// that its file lacks: a clean drawing is removed, its canvas told
        /// `removed` once and its record gone; one with an element its file
        /// lacks enters the conflict over the removal and keeps the element,
        /// its record stored and its canvas told nothing; one already removed
        /// stays so and its canvas hears nothing. While held, each refuses a
        /// push `moving`; once settled, each one's flag is gone and its io
        /// lock free, and the settle answers no error.
        #[tokio::test]
        async fn a_delete_hold_settles_each_drawing_by_what_its_file_lacks() {
            let paths = ["a.excalidraw", "b.excalidraw", "c.excalidraw"];
            let seed = body(json!([]));
            let fx = fixture(&paths.map(|path| (path, seed.as_str())));
            let (clean, mut clean_frames) = attach(&fx, paths[0], "w1").await;
            let (drawn, mut drawn_frames) = attach(&fx, paths[1], "w2").await;
            let (gone, mut gone_frames) = attach(&fx, paths[2], "w3").await;
            assert_eq!(
                push(&drawn, "drawn"),
                "Ok(())",
                "fixture: a confirmed element"
            );
            gone.session().mark_removed();
            for frames in [&mut clean_frames, &mut drawn_frames, &mut gone_frames] {
                drain(frames);
            }
            let lease = own_delete(&fx, &paths).await;
            let hold = bounded(fx.registry.hold_delete(&owned(&paths), &lease))
                .await
                .expect("the hold is not refused");
            let held = [&clean, &drawn, &gone].map(|canvas| push(canvas, "late"));
            let settled = format!("{:?}", bounded(hold.retire_removed(&fx.workspace)).await);
            let mut after = Vec::new();
            for ((canvas, frames), path) in [
                (&clean, &mut clean_frames),
                (&drawn, &mut drawn_frames),
                (&gone, &mut gone_frames),
            ]
            .into_iter()
            .zip(paths)
            {
                let session = canvas.session();
                after.push((
                    image_of(session).2,
                    in_removal_conflict(session),
                    record_on_disk(&fx, path, "drawn"),
                    kinds(frames),
                    hold_of(session),
                    session.test_io_lock().try_lock().is_ok(),
                ));
            }
            let left = |state, conflict, record: &str, heard: &[&str]| {
                (
                    state,
                    conflict,
                    record.to_string(),
                    heard
                        .iter()
                        .map(|kind| kind.to_string())
                        .collect::<Vec<_>>(),
                    "None".to_string(),
                    true,
                )
            };
            assert_eq!(
                (held, settled, after),
                (
                    [
                        "Err(Moving)".to_string(),
                        "Err(Moving)".to_string(),
                        "Err(Moving)".to_string()
                    ],
                    "Ok(())".to_string(),
                    vec![
                        left("removed", false, "missing", &["removed"]),
                        left("conflicted", true, "conflicted drawn", &[]),
                        left("removed", false, "missing", &[]),
                    ]
                ),
                "(a push while held per drawing, the settle's answer, per drawing (its state, in \
                 the conflict over the removal, its record, its canvas's frames, its hold, its io \
                 lock free) once settled)"
            );
        }

        /// A delete's hold dropped unsettled leaves a drawing as it was: a
        /// push meanwhile is refused `moving` and changes nothing, and once the
        /// hold is dropped its scene, version and state are those it had, its
        /// canvas is told nothing, its io lock is free and its next push is
        /// taken. A hold that meets a drawing another token holds is refused
        /// busy, and one whose lease does not cover a path is refused failed:
        /// either takes back the flag it set on the drawing before, and the
        /// other token's flag stands.
        #[tokio::test]
        async fn a_dropped_or_refused_delete_hold_leaves_each_drawing_as_it_was() {
            let paths = ["a.excalidraw", "b.excalidraw"];
            let seed = body(json!([]));
            let fx = fixture(&paths.map(|path| (path, seed.as_str())));
            let (first, mut frames) = attach(&fx, paths[0], "w1").await;
            let (second, _second_frames) = attach(&fx, paths[1], "w2").await;
            assert_eq!(
                push(&first, "drawn"),
                "Ok(())",
                "fixture: a confirmed element"
            );
            drain(&mut frames);
            let before = image_of(first.session());
            let lease = own_delete(&fx, &paths).await;
            let hold = bounded(fx.registry.hold_delete(&owned(&paths), &lease))
                .await
                .expect("the hold is not refused");
            let held = (push(&first, "late"), image_of(first.session()));
            drop(hold);
            let dropped = (
                hold_of(first.session()),
                image_of(first.session()),
                kinds(&mut frames),
                first.session().test_io_lock().try_lock().is_ok(),
            );
            let next = push(&first, "next");

            let other = fx
                .registry
                .prepare_for_move(paths[1], &lease)
                .expect("the preparation is not refused")
                .expect("a live drawing is at the path");
            let flag = hold_of(second.session());
            let busy = matches!(
                bounded(fx.registry.hold_delete(&owned(&paths), &lease)).await,
                Err(Refused::Busy)
            );
            let busy = (
                busy,
                hold_of(first.session()),
                hold_of(second.session()) == flag,
            );
            drop(other);
            drop(lease);
            let narrow = own_delete(&fx, &paths[..1]).await;
            let failed = matches!(
                bounded(fx.registry.hold_delete(&owned(&paths), &narrow)).await,
                Err(Refused::Failed(_))
            );
            let failed = (failed, hold_of(first.session()), hold_of(second.session()));
            assert_eq!(
                (held, dropped, next, busy, failed),
                (
                    ("Err(Moving)".to_string(), before.clone()),
                    ("None".to_string(), before, Vec::<String>::new(), true),
                    "Ok(())".to_string(),
                    (true, "None".to_string(), true),
                    (true, "None".to_string(), "None".to_string())
                ),
                "((a push while held, the drawing), (its hold, the drawing, its canvas's frames, \
                 its io lock free) once dropped, its next push, (a hold meeting another token's \
                 flag refused busy, the first drawing's hold, the other flag standing), (a hold \
                 under a lease that misses a path refused failed, the holds))"
            );
        }

        /// A delete's hold of drawings its caller flagged
        /// ([`SceneRegistry::hold_flagged`]) is the hold [`hold_delete`]
        /// answers. While it lives each drawing refuses a push `moving`.
        /// Settled, a clean drawing is removed, its canvas told `removed`
        /// once and its record gone, and one with an element its file lacks
        /// is in the conflict over the removal with its element and a stored
        /// record, its canvas told nothing. Dropped unsettled, it leaves each
        /// drawing as it was, its flag gone, its io lock free and its next
        /// push taken. Under a lease that does not cover a token's path it is
        /// refused, every token dropped, and each drawing takes its next push.
        ///
        /// [`hold_delete`]: SceneRegistry::hold_delete
        #[tokio::test]
        async fn a_hold_of_flagged_drawings_settles_them_or_takes_their_flags_back() {
            let paths = ["a.excalidraw", "b.excalidraw"];
            let seed = body(json!([]));
            let flag = |fx: &Fixture, lease: &Lease| -> Vec<Leaving> {
                paths
                    .iter()
                    .map(|path| {
                        fx.registry
                            .prepare_for_move(path, lease)
                            .expect("the flag is set")
                            .expect("a live drawing is at the path")
                    })
                    .collect()
            };
            let settled = {
                let fx = fixture(&paths.map(|path| (path, seed.as_str())));
                let (clean, mut clean_frames) = attach(&fx, paths[0], "w1").await;
                let (drawn, mut drawn_frames) = attach(&fx, paths[1], "w2").await;
                assert_eq!(
                    push(&drawn, "drawn"),
                    "Ok(())",
                    "fixture: a confirmed element"
                );
                drain(&mut clean_frames);
                drain(&mut drawn_frames);
                let lease = own_delete(&fx, &paths).await;
                let hold = bounded(fx.registry.hold_flagged(flag(&fx, &lease), &lease))
                    .await
                    .expect("the hold is taken");
                let held = [&clean, &drawn].map(|canvas| push(canvas, "late"));
                let answer = format!("{:?}", bounded(hold.retire_removed(&fx.workspace)).await);
                let mut after = Vec::new();
                for ((canvas, frames), path) in
                    [(&clean, &mut clean_frames), (&drawn, &mut drawn_frames)]
                        .into_iter()
                        .zip(paths)
                {
                    let session = canvas.session();
                    after.push((
                        image_of(session).2,
                        in_removal_conflict(session),
                        record_on_disk(&fx, path, "drawn"),
                        kinds(frames),
                        hold_of(session),
                        session.test_io_lock().try_lock().is_ok(),
                    ));
                }
                (held, answer, after)
            };
            let dropped = {
                let fx = fixture(&paths.map(|path| (path, seed.as_str())));
                let (first, mut frames) = attach(&fx, paths[0], "w1").await;
                let (_second, _second_frames) = attach(&fx, paths[1], "w2").await;
                drain(&mut frames);
                let before = image_of(first.session());
                let lease = own_delete(&fx, &paths).await;
                let hold = bounded(fx.registry.hold_flagged(flag(&fx, &lease), &lease))
                    .await
                    .expect("the hold is taken");
                let held = push(&first, "late");
                drop(hold);
                let io_free = first.session().test_io_lock().try_lock().is_ok();
                (
                    held,
                    hold_of(first.session()),
                    image_of(first.session()) == before,
                    kinds(&mut frames),
                    io_free,
                    push(&first, "next"),
                )
            };
            let refused = {
                let fx = fixture(&paths.map(|path| (path, seed.as_str())));
                let (first, _first_frames) = attach(&fx, paths[0], "w1").await;
                let (second, _second_frames) = attach(&fx, paths[1], "w2").await;
                let lease = own_delete(&fx, &paths).await;
                let flagged = flag(&fx, &lease);
                drop(lease);
                let narrow = own_delete(&fx, &paths[..1]).await;
                let failed = bounded(fx.registry.hold_flagged(flagged, &narrow))
                    .await
                    .is_err();
                (
                    failed,
                    [hold_of(first.session()), hold_of(second.session())],
                    [push(&first, "next"), push(&second, "next")],
                )
            };
            let left = |state, conflict, record: &str, heard: &[&str]| {
                (
                    state,
                    conflict,
                    record.to_string(),
                    heard
                        .iter()
                        .map(|kind| kind.to_string())
                        .collect::<Vec<_>>(),
                    "None".to_string(),
                    true,
                )
            };
            assert_eq!(
                (settled, dropped, refused),
                (
                    (
                        ["Err(Moving)".to_string(), "Err(Moving)".to_string()],
                        "Ok(())".to_string(),
                        vec![
                            left("removed", false, "missing", &["removed"]),
                            left("conflicted", true, "conflicted drawn", &[]),
                        ]
                    ),
                    (
                        "Err(Moving)".to_string(),
                        "None".to_string(),
                        true,
                        Vec::<String>::new(),
                        true,
                        "Ok(())".to_string()
                    ),
                    (
                        true,
                        ["None".to_string(), "None".to_string()],
                        ["Ok(())".to_string(), "Ok(())".to_string()]
                    ),
                ),
                "((a push while held per drawing, the settle's answer, per drawing (its state, in \
                 the conflict over the removal, its record, its canvas's frames, its hold, its io \
                 lock free) once settled), (a push while held, the hold, the drawing as before, \
                 its canvas's frames, its io lock free, its next push) once dropped, (refused \
                 under a lease that misses a path, the holds, the next pushes))"
            );
        }
    }
}

//! Live document sessions: the server-side authority for collaborative
//! editing over `@codemirror/collab`'s update-log model.
//!
//! One `DocSession` per attached workspace-relative path. Clients push
//! `{version, updates}` batches; the authority accepts a batch only at
//! the matching version (a stale push is answered `push-stale` and the
//! client rebases), applies it all-or-nothing through the pure UTF-16
//! applier in [`changes`], appends to a bounded update log, and fans
//! the committed updates to every attachment, including the sender
//! (the own-clientID echo is the sender's confirmation). The authority
//! never transforms.
//!
//! A version counts the updates of one `DocSession` object and says
//! nothing of another's. A path gets a new object, numbered from the disk
//! or from a recovery record, whenever its session is built again, so every
//! object mints an opaque `epoch` and puts it on each versioned frame and
//! HTTP view. A client that names the epoch it holds is answered
//! incrementally only by the object that issued its version, and its push
//! or write is refused by any other. See [`DocSession::epoch`].
//!
//! Fan-out uses one unbounded mpsc outbox per attachment, and every
//! server->client frame is enqueued while the session state lock is
//! held: doc updates are keystroke-scale and must never drop or
//! reorder (a lost update permanently desyncs a client), so each
//! socket sees a strict per-session FIFO consistent with version
//! order. The wire shapes come from `crate::routes::doc`, the single
//! source for the doc ws contract.
//!
//! While a session is live the server is the single writer to disk:
//! the flusher debounces dirty sessions to atomic CAS writes, and the
//! reconciler adopts clean external writes as synthetic `$disk`
//! updates and retains dirty divergence for three-way resolution.
//! Because a
//! filesystem's mtime and read-after-write cannot be trusted to
//! identify our own flush echoes (network FUSE mounts re-stamp mtime
//! and serve stale/empty reads), the reconciler also checks disk
//! content against the session's [`DiskEchoRing`] and defers
//! suspicious fold-ins until a second observation corroborates them.
//!
//! State locks are std mutexes with short critical sections, never
//! held across await; lock order is registry map, then session state.
//! Each session additionally has an async `io_lock` serializing its
//! flush and reconcile disk IO end to end (token capture through
//! commit), acquired before any state lock and held across those
//! awaits; without it a reconcile can classify the disk between a
//! flush's write and its token commit and mistake the flush's own
//! echo for an external edit. A flush's write of the file hands the lock's
//! guard to the blocking job that writes, which takes in the write (token,
//! baseline, echo) before it lets go, so a caller dropped mid-write cannot
//! split the write from what the session knows of it. A move of a session's
//! file holds the lock from its last write of the session through its
//! rename, the session marked removed meanwhile ([`Leaving`]).
//!
//! Every write and removal of a session's pair in the editor-session store
//! (its recovery record and the journal beside it) runs under the session's
//! record slot, an async lock whose data is what the session knows of that
//! pair ([`RecordSlot`]). Its guard also covers the capture that decides the
//! step: a rebase of unwritten text or an invalidation of a state with
//! nothing unwritten, as the state reads under it, and the settling of the
//! slot from what the store answered. The order is `io_lock`, then the slot,
//! then the state lock; no path waits for the slot with the state lock held,
//! and the flusher tick's record step takes the slot alone. Records therefore
//! land in the order their states were captured, and a removal decided for a
//! clean state can never delete the record of a newer, dirty one.
//!
//! A path's session is built under that path's lock ([`PathLocks`]), held
//! from before the disk read through the insert, which a classic write on the
//! disk path takes around its last check and rename. The load that builds it
//! is one job of the blocking pool, which owns the lock's guard from its first
//! read of the record store to its last write there and hands it back with
//! its answer: a caller dropped meanwhile lets no other load of the path past
//! the lock until the job has ended. When a workspace opens,
//! [`DocRegistry::load_recoveries`] turns the records a previous process left
//! into detached sessions before the workspace serves a request, so no path
//! whose text the file lacks is ever treated as free.

pub mod changes;
#[cfg(test)]
pub(crate) mod held_cell;
mod journal;
pub(crate) mod recovery;

use crate::collab_sessions::CloseEnd;
use chan_library::StopKind;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chan_workspace::sidecar_store::{AppendHandle, Outcome};
use chan_workspace::{
    semantic_write_budget, ChanError, FileStat, Look, Published, WatchEvent, WatchKind, Workspace,
    WorkspacePath, WriteFailure, TEXT_WRITE_LIMIT,
};
use rand::RngCore;
use tokio::sync::{broadcast, mpsc, watch, Notify};

#[cfg(test)]
use crate::collab_sessions::MergeOutcome;
use crate::collab_sessions::{
    keep_notices, look_at_disk, unreadable_disk_hash, ClosedSessions, DurableBaseline, FreezeHold,
    Freezes, HttpReadView, HttpWriteView, KeptNotice, RecoveryNotice, SessionConflict,
    SessionState, REMOVED_DISK_MARKER, UNREADABLE_DISK_MARKER,
};
pub(crate) use crate::collab_sessions::{ChosenOver, HttpReplaceOutcome, Resolution};
use crate::collab_sessions::{FlushWrite, IoGuard};
use crate::disk_echo::{content_hash, DiskEchoRing};
use crate::doc_sessions::recovery::{
    GoneFiles, RecoveryAuthority, RecoveryBaseline, RecoveryConflict, RecoveryKind, RecoveryRecord,
    RecoveryState,
};
use crate::path_locks::PathLocks;
use crate::routes::doc::{PeerCursor, ServerFrame};
use crate::self_writes::{
    check_write_preconditions_based, LiveAuthority, PathLook, SelfWrites, WritePreconditionError,
    WritePreconditions,
};
use crate::state::StateAccessError;
use crate::state::WorkspaceCellLock;
use changes::{changeset_cost, ApplyError, ChangeSetJson, ChangedLines, DiffBudget, UpdateJson};

/// Update-log ring caps. Attached clients never need the log (their
/// outboxes are lossless); it serves only `pull` requests and
/// `?version=` reconnects, so a bounded ring with snapshot fallback
/// below the base is enough.
const DOC_LOG_MAX_UPDATES: usize = 512;
const DOC_LOG_MAX_BYTES: usize = 256 * 1024;

/// How many times a disk fold or a reload diffs off the state lock before
/// it diffs under it. An attempt is thrown away when an update lands while
/// it diffs, so a session that keeps changing still takes the disk's text.
const OFF_LOCK_ATTEMPTS: usize = 3;

/// Line hunks and the one span over the same changed lines insert the same
/// new lines, so the hunks cost more of the log only where the lines kept
/// between them are shorter than the sections the hunks spend around them.
/// Past this multiple of the one span's cost the one span is logged.
const HUNKS_COST_FACTOR: usize = 2;

/// Runs between a replacement's diff off the state lock and the commit that
/// takes the lock again.
#[cfg(test)]
type OffLockProbe = Box<dyn FnMut(&DocSession) + Send>;

/// Runs inside `synthetic_changes` each time it diffs for the client id it
/// was set for, wherever that call is made.
#[cfg(test)]
type DiffHook = Box<dyn FnMut() + Send>;

/// A test's hook on the release of a push's hold on its slot, called with
/// the session's path.
#[cfg(test)]
type ReleaseHook = Box<dyn FnOnce(&str) + Send>;

/// The diff hooks set, by client id. Tests run in parallel, so each names a
/// client id of its own.
#[cfg(test)]
static DIFF_HOOKS: Mutex<Vec<(String, DiffHook)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn run_diff_hook(client_id: &str) {
    let mut hooks = DIFF_HOOKS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, hook)) = hooks.iter_mut().find(|(id, _)| id == client_id) {
        hook();
    }
}

/// Debounce between a session turning dirty and its disk flush; parity
/// with the SPA's classic autosave debounce.
const DOC_FLUSH_DEBOUNCE: Duration = Duration::from_millis(800);

/// How long a fully detached session survives before the reaper drops
/// it. A browser reload reattaches well within the grace window and
/// takes the cheap incremental-catch-up path instead of a snapshot.
const DOC_DETACH_GRACE: Duration = Duration::from_secs(30);

/// A divergent disk observation that cannot be verified as our own
/// echo must hold this long, unchanged, before it folds into the
/// session. One flusher tick past this re-observes and settles it, so
/// an honest external edit lands within ~two ticks of this; a transient
/// (an in-flight-upload artifact, a non-atomic replace gap) changes or
/// resolves within it and never destroys live state.
const CORROBORATE_AFTER: Duration = Duration::from_millis(300);

/// Flusher wake cadence; the debounce is measured against
/// `dirty_since`, the tick only bounds how late a flush can start.
const FLUSH_TICK: Duration = Duration::from_millis(200);

/// How long a push may take to be settled from the moment the route hands it
/// over: committed with its answer queued, or refused. A step of the push is
/// never taken as landed after it.
const PUSH_RECORD_DEADLINE: Duration = Duration::from_millis(1500);

/// Reserved synthetic-participant prefix. Client pushes carrying it
/// are rejected so a peer can never impersonate the disk or HTTP
/// reconcilers.
const RESERVED_CLIENT_PREFIX: char = '$';
const DISK_CLIENT: &str = "$disk";
static NEXT_CONFLICT_ID: AtomicU64 = AtomicU64::new(1);

/// All live doc sessions, keyed by workspace-relative POSIX path.
pub struct DocRegistry {
    sessions: Mutex<HashMap<String, Arc<DocSession>>>,
    /// Wakes the flusher out of its tick sleep (detach and forced
    /// flushes want sub-tick latency).
    flush_wake: Notify,
    next_attach_id: AtomicU64,
    /// Held by a removal, a reset, an import and every close for its span:
    /// while any holds, every push is refused, and so is every classic
    /// write a session would take.
    freezes: Arc<Freezes>,
    /// The tenant's per-path locks, shared with the drawing registry and
    /// the disk path of the files route.
    path_locks: Arc<PathLocks>,
    /// What the loads of recovery records recovered as a conflict or a
    /// draft, and the files they set aside, for the person to be told.
    /// Shared with each load's blocking job, which tells of its drafts and
    /// set-aside files itself before it returns, so a load whose caller is
    /// gone still tells of them.
    notices: Arc<Mutex<Vec<KeptNotice>>>,
    #[cfg(test)]
    build_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    read_gate: Mutex<Option<RecordGate>>,
    /// The length of a push's deadline, which a test shortens.
    #[cfg(test)]
    push_deadline: Mutex<Duration>,
}

/// One live document: the authority text plus everything needed to
/// serve attaches, pushes, and the disk integration.
pub struct DocSession {
    /// Workspace-relative POSIX path; the registry key.
    pub path: String,
    /// The id of this session object: 128 bits from the operating system's
    /// generator, minted when the object is built and printed as hex.
    ///
    /// `DocState::version` counts this object's updates, so the number
    /// means something only beside this id. It is fixed for the object's
    /// life, through every logged update, disk merge and log eviction: each
    /// path that changes the authority text logs an update, so one object
    /// is one continuous history. It is never a counter and never written
    /// to the recovery record or anywhere else: an object rebuilt from a
    /// record can be behind what its predecessor issued under the same
    /// numbers, and a fresh id is what tells a client so. Clients compare
    /// it for equality and read nothing else from it.
    epoch: String,
    state: Mutex<DocState>,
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
    /// The record slot: what this session knows of its pair in the
    /// editor-session store ([`RecordSlot`]), under the lock whose guard is
    /// the pair's one owner, held by each record step from its capture
    /// through the settling of its outcome. Taken after `io_lock` when both
    /// are held and before the state lock; see the module doc. Shared so that
    /// the blocking job of a record step owns its guard until the step's I/O
    /// has returned ([`SlotHeld`]).
    record_slot: Arc<tokio::sync::Mutex<RecordSlot>>,
    #[cfg(test)]
    fail_after_preflight: AtomicBool,
    #[cfg(test)]
    off_lock_probe: std::sync::Mutex<Option<OffLockProbe>>,
    #[cfg(test)]
    off_lock_gate: Mutex<Option<StoreGate>>,
    #[cfg(test)]
    record_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    write_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    store_gate: Mutex<Option<StoreGate>>,
    #[cfg(test)]
    resolve_gate: Mutex<Option<RecordGate>>,
    #[cfg(test)]
    file_write_gate: Mutex<Option<StoreGate>>,
    #[cfg(test)]
    push_hooks: PushHooks,
}

/// A test's hooks on a session's pushes.
#[cfg(test)]
#[derive(Default)]
struct PushHooks {
    /// Called by a push's job between two updates of its fold.
    between_updates: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// Holds the next push or whole-text write between its step's `Done` and
    /// its commit's state lock.
    commit: Mutex<Option<RecordGate>>,
    /// Called with the path where the next push or whole-text write lets go
    /// of the slot.
    released: Mutex<Option<ReleaseHook>>,
    /// What the folds of pushes walked on the blocking pool, for the push to
    /// hand to its caller's thread ([`changes::add_walk_counts`]).
    walked: Mutex<changes::WalkCounts>,
}

#[cfg(test)]
impl PushHooks {
    fn between_updates(&self) {
        if let Some(hook) = self
            .between_updates
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            hook();
        }
    }

    async fn wait_at_commit(&self) {
        let gate = self
            .commit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    fn at_release(&self, path: &str) -> AtRelease {
        AtRelease(
            self.released
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
                .map(|hook| (path.to_string(), hook)),
        )
    }

    fn note_walked(&self, walked: changes::WalkCounts) {
        let mut counts = self
            .walked
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        counts.scanned += walked.scanned;
        counts.copied += walked.copied;
        counts.allocations += walked.allocations;
    }

    fn take_walked(&self) -> changes::WalkCounts {
        std::mem::take(
            &mut *self
                .walked
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
}

/// What a session knows of its pair in the editor-session store: the data of
/// its record slot. The holder of the slot's guard is the one owner that may
/// extend, replace or remove the pair, from before it reads the state it
/// builds on until its I/O has returned and the slot is settled from what the
/// store answered (`Done`, `NotDone` or `Unknown`).
///
/// No durable artifact goes because its replacement could not be built or
/// written: a journal goes only once the record that replaces it, or the
/// removal of its record, is `Done`, and its removal is cleanup, never a
/// commit point, retried by the flusher's tick and failing no caller.
struct RecordSlot {
    /// What the store holds at the record's name.
    holds: Holds,
    /// The journal of the pair the slot last knew, recorded or unsettled;
    /// none for an absent slot.
    journal: SlotJournal,
    /// The version the store's pair is known to replay to: set by a rebase
    /// that is `Done` and by a load, kept across a rebase that is not, and
    /// cleared when an invalidation is issued. None for an absent slot and
    /// for a record with nothing unwritten.
    recorded_version: Option<u64>,
    /// Set before a step's first I/O and cleared once the step's outcome is
    /// settled. A guard dropped any other way (its caller cancelled while
    /// the job ran, a job that panicked) leaves it set, and the next step
    /// that finds it set takes what the store holds as unsettled.
    in_flight: bool,
    /// The first error of a publication or a removal of the record since
    /// the last one that was `Done`. A journal's removal that fails is
    /// cleanup and notes none here.
    fault: Option<String>,
    /// Whether a removal of the record was issued and has not been seen
    /// `Done` since the slot last saw a record published or the name
    /// emptied: every later invalidation publishes the empty record first
    /// ([`empty_record`]), since a removal of a name that may be gone already
    /// proves nothing by itself.
    removal_issued: bool,
    /// The one intent a flush holds outstanding ([`SlotIntent`]), from the
    /// moment it is `Done` in the store until its publication is settled. No
    /// flush captures again while one is outstanding: each further target
    /// would be one more past text an outside writer could match.
    intent: Option<Box<SlotIntent>>,
}

/// What the store holds at a session's record name, as its slot knows it.
enum Holds {
    /// No record.
    Absent,
    /// The record a step or a load last saw `Done`. One with nothing
    /// unwritten (its class none: the empty record, or a settled record a
    /// load could not remove) is owed its removal.
    Recorded(Recorded),
    /// Not known to equal the committed state: two forms of one state may be
    /// in the store, or a record and none. A rebase that is `Done` repairs
    /// it, or, with nothing unwritten, the removal of the record.
    Unsettled,
}

/// The record a slot holds.
struct Recorded {
    /// The id the record names as the one journal that may extend it; none
    /// for a record an older release wrote and for a skipped marker, which
    /// no journal can extend.
    id: Option<String>,
    /// What the record says of the session.
    on_record: OnRecord,
    /// The intent the pair answers as outstanding at a load: the journal's
    /// last `intent` or `cancel` frame, else the record's `intent` field.
    intent: Option<journal::Intent>,
}

/// What a record says of its session's lifecycle and baseline, which a
/// later record step compares with the session's own.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OnRecord {
    class: RecordClass,
    baseline_hash: u64,
    baseline_version: u64,
    budget: u64,
}

/// The class of a record's lifecycle.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RecordClass {
    /// Nothing unwritten: clean or removed, the empty record included.
    None,
    /// Dirty.
    Unwritten,
    /// In the conflict of this id.
    Conflicted(String),
}

impl OnRecord {
    /// What `record` says.
    fn of_record(record: &RecoveryRecord) -> Self {
        Self {
            class: match &record.lifecycle {
                RecoveryState::Clean | RecoveryState::Removed => RecordClass::None,
                RecoveryState::Dirty => RecordClass::Unwritten,
                RecoveryState::Conflicted { conflict } => {
                    RecordClass::Conflicted(conflict.id.clone())
                }
            },
            baseline_hash: record.baseline.content_hash,
            baseline_version: record.baseline.authority_version,
            budget: record.authority.write_budget,
        }
    }

    /// What a record of `st` says, as [`record_of`] writes it.
    fn of_state(st: &DocState) -> Self {
        Self {
            class: match &st.session_state {
                SessionState::Conflicted(conflict) => RecordClass::Conflicted(conflict.id.clone()),
                state if state.is_dirty() => RecordClass::Unwritten,
                _ => RecordClass::None,
            },
            baseline_hash: st.baseline.content_hash,
            baseline_version: st.baseline.authority_version,
            budget: st.write_budget,
        }
    }
}

/// The journal of a slot's pair, which the slot always knows.
enum SlotJournal {
    /// None of the record's: it was written under a new id, so any file at
    /// the journal's name holds nothing the session needs. `owed` says a
    /// file may be there, void or extending the record only by a step that
    /// was never committed, and its removal is owed. A journal the slot
    /// creates replaces whatever is at the name, which ends what is owed.
    None { owed: bool },
    /// A journal this slot created and alone appends to, through its handle,
    /// with its bytes and batches so far. Closed by dropping it.
    Own {
        handle: AppendHandle,
        bytes: usize,
        batches: usize,
    },
    /// A journal that replays to the head and that this slot did not create:
    /// every session a load built from a pair with a journal starts so.
    /// Nothing is appended to it and none is created over it; only a rebase
    /// that is `Done` makes it void.
    Foreign,
}

/// A flush's intent while it is outstanding in its session's slot: the word,
/// durable in the store before the file is written, that the flush is about
/// to publish exactly these bytes as this version's text.
struct SlotIntent {
    /// The version, and the length and SHA-256 of the bytes handed to the
    /// writer.
    intent: journal::Intent,
    /// Those bytes.
    // Read where a maybe-published intent is published again.
    #[allow(dead_code)]
    bytes: Arc<str>,
    /// Whether the flush is a conflict's overwrite.
    // Read where a maybe-published intent is settled.
    #[allow(dead_code)]
    overwrite: bool,
    /// What the intent was captured over: for a plain flush, the session's
    /// baseline. An overwrite's intent is not classed against a baseline,
    /// though it holds the baseline here too.
    // Read where a look at the file is classed against the intent.
    #[allow(dead_code)]
    over: Over,
    note: IntentNote,
}

/// What a slot knows of the publication of its outstanding intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntentNote {
    /// The intent is `Done` in the store and no publication of its bytes can
    /// have reached the file: from its write until the writer's answer is
    /// noted.
    Open,
    /// A publication of its bytes may have reached the file: the writer
    /// answered `Unknown`, or the next holder of the io lock found the intent
    /// open with no flush running (its flush was stopped with the runtime or
    /// lost its job).
    MaybePublished,
    /// The writer answered success, and the settlement is not `Done` yet.
    Published,
}

/// What an intent was captured over, fixed at its capture and held in memory
/// only.
// Read where a look at the file is classed against the intent.
#[allow(dead_code)]
enum Over {
    /// A plain flush's: the session's baseline, as its normalised text.
    Baseline(String),
}

impl RecordSlot {
    /// A slot whose store holds nothing: a session built from its file.
    fn absent() -> Self {
        Self {
            holds: Holds::Absent,
            journal: SlotJournal::None { owed: false },
            recorded_version: None,
            in_flight: false,
            fault: None,
            removal_issued: false,
            intent: None,
        }
    }

    /// A slot over `record`, which a load found or wrote, with a journal of
    /// its id beside it where `foreign` says so: the pair replays to the
    /// record's version, unless the record holds nothing unwritten. With no
    /// such journal, whatever is at the journal's name is void, and the
    /// load's own removal of it (a void journal, a damaged one it preserved,
    /// the one a merge's record voids) may have failed, so its removal is
    /// owed; a foreign journal is the pair's, and nothing is owed for it.
    fn loaded(record: &RecoveryRecord, foreign: bool) -> Self {
        let on_record = OnRecord::of_record(record);
        let recorded_version =
            (on_record.class != RecordClass::None).then_some(record.authority.version);
        Self {
            holds: Holds::Recorded(Recorded {
                id: record.journal.clone(),
                on_record,
                intent: record.intent.clone(),
            }),
            journal: if foreign {
                SlotJournal::Foreign
            } else {
                SlotJournal::None { owed: true }
            },
            recorded_version,
            ..Self::absent()
        }
    }

    /// A slot over an older release's skipped marker, which says nothing of
    /// the session: a record with nothing unwritten.
    fn marker() -> Self {
        Self {
            holds: Holds::Recorded(Recorded {
                id: None,
                on_record: OnRecord {
                    class: RecordClass::None,
                    baseline_hash: 0,
                    baseline_version: 0,
                    budget: 0,
                },
                intent: None,
            }),
            ..Self::absent()
        }
    }

    /// This slot once a load's removal of its record answered `removed`:
    /// absent after `Done`, as it was after `NotDone`, unsettled after
    /// `Unknown`; a later invalidation of either publishes the empty record
    /// first.
    fn removed_at_load(mut self, removed: Outcome<()>) -> Self {
        match removed {
            Outcome::Done(()) => return Self::absent(),
            Outcome::NotDone(error) => {
                self.note(error);
            }
            Outcome::Unknown(error) => {
                self.note(error);
                self.holds = Holds::Unsettled;
                self.recorded_version = None;
            }
        }
        self.removal_issued = true;
        self
    }

    /// This slot once a load's keep of a gone file's text as a draft
    /// answered an error: unsettled, with no version and a removal counted
    /// as issued, since the keep removes the record once its draft is
    /// proven and that removal may have run. Its session holds the text in
    /// conflict, so the tick's rebase repairs the slot, and until that is
    /// `Done` the session is unrecorded.
    fn draft_not_kept(mut self) -> Self {
        self.holds = Holds::Unsettled;
        self.recorded_version = None;
        self.removal_issued = true;
        self
    }

    /// Whether the store's pair is current for `st`: it replays to the
    /// head's version, and its record names a journal id and says the
    /// session's class (never none), baseline and budget. A record that
    /// names no id (an older release's) is never current: a journal beside
    /// it is void, so every batch appended there would be lost at a crash,
    /// and the tick rebases it under a new id instead. The pair also carries
    /// the intent it should ([`Self::intent_due`]), so a pair is never current
    /// while a published intent's settlement is owed. Read under the state
    /// lock with the slot held.
    fn current(&self, st: &DocState) -> bool {
        self.current_with(st, self.intent_due())
    }

    /// Whether the store's pair is current for `st` as [`Self::current`]
    /// says, but carrying `intent` as its outstanding intent.
    fn current_with(&self, st: &DocState, intent: Option<&journal::Intent>) -> bool {
        self.recorded_version == Some(st.version)
            && matches!(
                &self.holds,
                Holds::Recorded(recorded)
                    if recorded.id.is_some()
                        && recorded.on_record.class != RecordClass::None
                        && recorded.on_record == OnRecord::of_state(st)
                        && recorded.intent.as_ref() == intent
            )
    }

    /// The intent every record written now carries: the outstanding intent
    /// while it is open or maybe published; none with no intent, and none for
    /// a published one, whose settlement records the published text with no
    /// intent.
    fn intent_due(&self) -> Option<&journal::Intent> {
        self.intent
            .as_ref()
            .filter(|held| held.note != IntentNote::Published)
            .map(|held| &held.intent)
    }

    /// The note of the outstanding intent, if one is.
    fn intent_note(&self) -> Option<IntentNote> {
        self.intent.as_ref().map(|held| held.note)
    }

    /// Take a step nobody settled as unsettled: the store may hold it, and a
    /// push's step may have left a file at the journal's name, its handle
    /// closed, that no journal of the slot's covers.
    fn take_unsettled_step(&mut self) {
        if std::mem::take(&mut self.in_flight) {
            self.holds = Holds::Unsettled;
            if let SlotJournal::None { owed } = &mut self.journal {
                *owed = true;
            }
        }
    }

    /// Take in what a frame step answered that makes the pair carry
    /// `carries` as its outstanding intent ([`Framed`]): an appended frame is
    /// counted, a created journal is the slot's own, a record published in
    /// place of a creation that failed replaces the pair; a step not known
    /// leaves the slot unsettled, and a creation not known owes the removal
    /// of whatever is at the journal's name. The error, where it is not `Done`,
    /// is noted as a record step's is.
    fn framed(&mut self, ran: Framed, carries: Option<journal::Intent>) -> Result<(), String> {
        self.in_flight = false;
        let landed = match ran {
            Framed::Appended { outcome, len } => match outcome {
                Outcome::Done(()) => {
                    if let SlotJournal::Own { bytes, .. } = &mut self.journal {
                        *bytes += len;
                    }
                    Ok(())
                }
                Outcome::NotDone(error) => Err(self.note(error)),
                Outcome::Unknown(error) => {
                    self.holds = Holds::Unsettled;
                    Err(self.note(error))
                }
            },
            Framed::Created { outcome, len } => match outcome {
                Outcome::Done(handle) => {
                    self.journal = SlotJournal::Own {
                        handle,
                        bytes: len,
                        batches: 0,
                    };
                    Ok(())
                }
                Outcome::NotDone(error) => Err(self.note(error)),
                Outcome::Unknown(error) => {
                    self.holds = Holds::Unsettled;
                    self.journal = SlotJournal::None { owed: true };
                    Err(self.note(error))
                }
            },
            // As a push's record step after a failed creation: known only
            // where it is `Done`, whose new id voids a journal the creation
            // may have left, whose removal is then owed.
            Framed::Rebased {
                wrote,
                outcome,
                creation_unknown,
            } => {
                if creation_unknown {
                    self.journal = SlotJournal::None { owed: true };
                }
                match outcome {
                    Outcome::Done(()) => {
                        let version = wrote.version;
                        self.replaced(Holds::Recorded(wrote.recorded));
                        self.recorded_version = Some(version);
                        Ok(())
                    }
                    Outcome::NotDone(error) if !creation_unknown => Err(self.note(error)),
                    Outcome::NotDone(error) | Outcome::Unknown(error) => {
                        self.holds = Holds::Unsettled;
                        Err(self.note(error))
                    }
                }
            }
        };
        if landed.is_ok() {
            if let Holds::Recorded(recorded) = &mut self.holds {
                recorded.intent = carries;
            }
        }
        landed
    }

    /// Whether `st` holds unwritten text that no pair in the store is known
    /// to replay to: the store may hold the head in an older form or a newer
    /// one, but not an older head. What a close and a removal's hold judge
    /// a session by.
    fn unrecorded(&self, st: &DocState) -> bool {
        st.session_state.is_dirty() && self.recorded_version != Some(st.version)
    }

    /// Whether anything is owed for `st`: a rebase of unwritten text whose
    /// pair is not current, an invalidation of a state with nothing
    /// unwritten over a slot that is not absent, a journal's removal, or the
    /// settling of a step whose outcome nobody took.
    fn owes(&self, st: &DocState) -> bool {
        self.in_flight
            || self.journal_owed()
            || match &self.holds {
                Holds::Unsettled => true,
                Holds::Absent => st.session_state.is_dirty(),
                Holds::Recorded(_) => !st.session_state.is_dirty() || !self.current(st),
            }
    }

    /// Whether the reaper may close the session: the slot is absent and
    /// settled, with nothing owed.
    fn reapable(&self) -> bool {
        matches!(self.holds, Holds::Absent) && !self.in_flight && !self.journal_owed()
    }

    /// Whether the removal of a file at the journal's name is owed.
    fn journal_owed(&self) -> bool {
        matches!(self.journal, SlotJournal::None { owed: true })
    }

    /// Whether the store may hold something other than what the slot knows:
    /// a step whose outcome nobody settled, or one that was not known. The
    /// slot's repair, a record step, settles it.
    fn unsettled(&self) -> bool {
        self.in_flight || matches!(self.holds, Holds::Unsettled)
    }

    /// Mark a push's step as issued, and answer the version the slot held
    /// before it. The step carries text that is not committed, so from here
    /// until its commit the store may hold that text and not the head: the
    /// slot holds no version meanwhile, and a close judges the session
    /// unrecorded. Unlike a rebase, which writes the committed state again.
    fn issue_push(&mut self) -> Option<u64> {
        self.in_flight = true;
        self.recorded_version.take()
    }

    /// Take in what a push's step answered: a journal it created is the
    /// slot's own, a frame it appended is counted, a record it published
    /// replaces the pair, and a creation whose outcome is not known owes the
    /// removal of whatever is at the journal's name. The step's error, where
    /// it is not `Done`, is noted as a record step's is. A record step that
    /// follows a creation whose outcome is not known is itself known only
    /// where it is `Done`, whose new id voids that journal.
    fn took(&mut self, ran: PushRan) -> Result<(), Missed> {
        match ran {
            PushRan::Appended { outcome, len } => match outcome {
                Outcome::Done(()) => {
                    if let SlotJournal::Own { bytes, batches, .. } = &mut self.journal {
                        *bytes += len;
                        *batches += 1;
                    }
                    Ok(())
                }
                Outcome::NotDone(error) => Err(Missed::NotDone(self.note(error))),
                Outcome::Unknown(error) => Err(Missed::Unknown(self.note(error))),
            },
            PushRan::Created { handle, len } => {
                self.journal = SlotJournal::Own {
                    handle,
                    bytes: len,
                    batches: 1,
                };
                Ok(())
            }
            PushRan::Recorded {
                wrote,
                outcome,
                creation_unknown,
            } => {
                if creation_unknown {
                    self.journal = SlotJournal::None { owed: true };
                }
                match outcome {
                    Outcome::Done(()) => {
                        self.replaced(Holds::Recorded(wrote.recorded));
                        Ok(())
                    }
                    Outcome::NotDone(error) if !creation_unknown => {
                        Err(Missed::NotDone(self.note(error)))
                    }
                    Outcome::NotDone(error) | Outcome::Unknown(error) => {
                        Err(Missed::Unknown(self.note(error)))
                    }
                }
            }
        }
    }

    /// Note `error` as the fault where none is noted yet, and answer its
    /// text.
    fn note(&mut self, error: ChanError) -> String {
        let text = error.to_string();
        if self.fault.is_none() {
            self.fault = Some(text.clone());
        }
        text
    }

    /// Mark `plan`'s I/O as issued, and answer the version the slot held
    /// before it: an invalidation clears it, and its removal counts as
    /// issued, whatever the outcome turns out to be.
    fn issue(&mut self, plan: &Plan) -> Option<u64> {
        self.in_flight = true;
        let before = self.recorded_version;
        if !matches!(plan, Plan::Rebase(_)) {
            self.recorded_version = None;
            self.removal_issued = true;
        }
        before
    }

    /// The store's name now holds `holds` and nothing of the pair before it:
    /// a publication or a removal that is `Done`. The old journal is void,
    /// its handle closed here, and its file's removal owed. A published
    /// intent is settled by it: every record written once the intent is
    /// noted published holds the published text as its baseline and carries
    /// no intent, and a removal leaves none.
    fn replaced(&mut self, holds: Holds) {
        self.journal = SlotJournal::None {
            owed: !matches!(self.journal, SlotJournal::None { owed: false }),
        };
        self.holds = holds;
        self.fault = None;
        self.removal_issued = false;
        if self.intent_note() == Some(IntentNote::Published) {
            self.intent = None;
        }
    }

    /// Settle the slot from what `ran` answered; `before` is the version the
    /// slot held before the step's I/O. The error is the step's, where its
    /// last operation is not `Done`.
    fn settle(&mut self, ran: Ran, before: Option<u64>) -> Result<(), String> {
        self.in_flight = false;
        match ran {
            Ran::Rebase { wrote, outcome } => match outcome {
                Outcome::Done(()) => {
                    self.replaced(Holds::Recorded(wrote.recorded));
                    self.recorded_version = Some(wrote.version);
                    Ok(())
                }
                Outcome::NotDone(error) => Err(self.note(error)),
                Outcome::Unknown(error) => {
                    self.holds = Holds::Unsettled;
                    Err(self.note(error))
                }
            },
            Ran::Remove(outcome) => self.removed(outcome, before),
            Ran::Empty {
                wrote,
                published,
                removed,
            } => match (published, removed) {
                (Outcome::Done(()), Some(removed)) => {
                    self.replaced(Holds::Recorded(wrote.recorded));
                    self.removed(removed, None)
                }
                (Outcome::Done(()), None) => {
                    self.replaced(Holds::Recorded(wrote.recorded));
                    Ok(())
                }
                (Outcome::NotDone(error), _) => {
                    self.recorded_version = before;
                    Err(self.note(error))
                }
                (Outcome::Unknown(error), _) => {
                    self.holds = Holds::Unsettled;
                    Err(self.note(error))
                }
            },
        }
    }

    /// Settle the removal of the record from `outcome`; `before` is the
    /// version a `NotDone` keeps.
    fn removed(&mut self, outcome: Outcome<()>, before: Option<u64>) -> Result<(), String> {
        match outcome {
            Outcome::Done(()) => {
                self.replaced(Holds::Absent);
                self.recorded_version = None;
                self.journal = SlotJournal::None { owed: true };
                Ok(())
            }
            Outcome::NotDone(error) => {
                self.recorded_version = before;
                self.removal_issued = true;
                Err(self.note(error))
            }
            Outcome::Unknown(error) => {
                self.holds = Holds::Unsettled;
                self.removal_issued = true;
                Err(self.note(error))
            }
        }
    }
}

/// How a record step treats the committed state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recording {
    /// What is owed only: a rebase of unwritten text whose pair is not
    /// current, an invalidation over a slot that is not absent. The
    /// flusher's tick.
    Owed,
    /// The record of the committed state whatever the slot holds: a rebase
    /// of unwritten text, a compaction where its pair is current, and an
    /// invalidation of a state with nothing unwritten over any slot. Every
    /// record step but the tick's.
    Always,
}

/// The store I/O of a record step.
enum Plan {
    /// Publish the record of the session's unwritten text.
    Rebase(Box<RecoveryRecord>),
    /// Remove the record: the first try of an invalidation.
    Remove,
    /// Publish the empty record, then remove it: every later try of an
    /// invalidation, each step a new attempt.
    Empty(Box<RecoveryRecord>),
}

/// What a record a step publishes says, for its slot.
struct Wrote {
    recorded: Recorded,
    version: u64,
}

impl Wrote {
    fn of(record: &RecoveryRecord) -> Self {
        Self {
            recorded: Recorded {
                id: record.journal.clone(),
                on_record: OnRecord::of_record(record),
                intent: record.intent.clone(),
            },
            version: record.authority.version,
        }
    }
}

/// What a record step's I/O answered.
enum Ran {
    Rebase {
        wrote: Wrote,
        outcome: Outcome<()>,
    },
    Remove(Outcome<()>),
    /// The empty record's publication and, where that is `Done`, its
    /// removal.
    Empty {
        wrote: Wrote,
        published: Outcome<()>,
        removed: Option<Outcome<()>>,
    },
}

impl Plan {
    /// Do the plan's I/O for `path`'s pair in `workspace`. Blocking.
    fn run(self, workspace: &Workspace, path: &str) -> Ran {
        match self {
            Self::Rebase(record) => Ran::Rebase {
                wrote: Wrote::of(&record),
                outcome: recovery::store_reported(workspace, &record),
            },
            Self::Remove => Ran::Remove(recovery::remove_document_record(workspace, path)),
            Self::Empty(record) => {
                let published = recovery::store_reported(workspace, &record);
                let removed = matches!(published, Outcome::Done(()))
                    .then(|| recovery::remove_document_record(workspace, path));
                Ran::Empty {
                    wrote: Wrote::of(&record),
                    published,
                    removed,
                }
            }
        }
    }
}

/// The record `st`, the state of `path`'s session, calls for, naming no
/// journal yet: `None` when the state holds nothing unwritten (clean or
/// removed), since the file then holds everything the session does and a
/// record would only be stale.
fn record_of(path: &str, st: &DocState) -> Option<RecoveryRecord> {
    let lifecycle = lifecycle_of(&st.session_state)?;
    Some(record_holding(
        path,
        st,
        lifecycle,
        st.text.clone(),
        st.version,
    ))
}

/// The lifecycle a record of a session in `state` says: `None` for a state
/// with nothing unwritten (clean or removed).
fn lifecycle_of(state: &SessionState) -> Option<RecoveryState> {
    match state {
        SessionState::Clean | SessionState::Removed => None,
        SessionState::Dirty { .. } => Some(RecoveryState::Dirty),
        SessionState::Observing { dirty_since, .. } => {
            dirty_since.is_some().then_some(RecoveryState::Dirty)
        }
        SessionState::Conflicted(conflict) => Some(RecoveryState::Conflicted {
            conflict: RecoveryConflict {
                id: conflict.id.clone(),
                baseline_version: conflict.baseline_version,
                disk_version: conflict.disk_version,
                authority_version: conflict.authority_version,
                disk_mtime_ns: conflict.disk_mtime_ns,
            },
        }),
    }
}

/// The record of `path`'s session in `st`, in `lifecycle`, holding `text` at
/// `version` as its authority over the state's baseline, naming no journal
/// yet.
fn record_holding(
    path: &str,
    st: &DocState,
    lifecycle: RecoveryState,
    text: String,
    version: u64,
) -> RecoveryRecord {
    RecoveryRecord::new(
        RecoveryKind::Document,
        path.to_string(),
        RecoveryAuthority {
            content: text,
            version,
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

/// The record of the head a push makes of `path`'s session in `st`, at
/// `version`, under a new journal id: dirty, or in its conflict with the
/// conflict's version following the head's, as the push's commit leaves the
/// session ([`SessionState::mark_dirty`]), carrying `intent`, the intent its
/// slot owes on record ([`RecordSlot::intent_due`]). Its text is left empty
/// for the push's job to fill.
fn pushed_record(
    path: &str,
    st: &DocState,
    version: u64,
    intent: Option<&journal::Intent>,
) -> RecoveryRecord {
    let lifecycle = match lifecycle_of(&st.session_state) {
        Some(RecoveryState::Conflicted { mut conflict }) => {
            conflict.authority_version = version;
            RecoveryState::Conflicted { conflict }
        }
        _ => RecoveryState::Dirty,
    };
    let mut record =
        record_holding(path, st, lifecycle, String::new(), version).with_journal(journal::new_id());
    record.intent = intent.cloned();
    record
}

/// The empty record of `path`: format 1, clean, the empty text at version 0
/// as its authority and its baseline, under the 2 MiB budget, naming a new
/// journal id and no intent. It holds no text of any session, a removed
/// one's kept text included, and passes validation under any budget, so it
/// can always be published over what the record's name holds, voiding the
/// pair there.
fn empty_record(path: &str) -> RecoveryRecord {
    RecoveryRecord::new(
        RecoveryKind::Document,
        path.to_string(),
        RecoveryAuthority {
            content: String::new(),
            version: 0,
            write_budget: TEXT_WRITE_LIMIT,
            flushed_mtime_ns: None,
        },
        RecoveryBaseline {
            content: String::new(),
            content_hash: content_hash(""),
            mtime_ns: None,
            authority_version: 0,
        },
        RecoveryState::Clean,
    )
    .with_journal(journal::new_id())
}

/// A record step's hold on its session's slot: the guard, which moves into
/// the step's blocking job and comes back with what the store answered.
/// Dropped, it leaves the session's record due (`recovery_pending`) while
/// the slot owes anything, so a guard dropped with its step in flight is met
/// by the flusher's next tick, and tells the state whether the slot holds an
/// intent (`intent_outstanding`).
struct SlotHeld {
    /// The mark of a push's step from before its first I/O until the step is
    /// known `NotDone` or committed. Declared first, so a mark dropped armed
    /// marks the path before the slot's guard is released and no load passes
    /// between the two.
    mark: Option<recovery::ArmedMark>,
    /// What a test runs where a push lets go of the slot.
    #[cfg(test)]
    at_release: AtRelease,
    slot: tokio::sync::OwnedMutexGuard<RecordSlot>,
    /// The workspace of a push's step, set where its mark is armed and
    /// declared after the guard, so it goes after the mark, whoever drops
    /// this and wherever: while a handle of the workspace lives the process
    /// refuses a second open of it, so no new session of the workspace can
    /// load the pair before the mark is in the set.
    _workspace: Option<Arc<Workspace>>,
    session: Arc<DocSession>,
}

impl SlotHeld {
    fn new(slot: tokio::sync::OwnedMutexGuard<RecordSlot>, session: Arc<DocSession>) -> Self {
        Self {
            mark: None,
            #[cfg(test)]
            at_release: AtRelease(None),
            slot,
            _workspace: None,
            session,
        }
    }

    /// Issue a push's step, before its first I/O into `workspace`'s store:
    /// arm its mark, keep a handle of the workspace until after the mark,
    /// and mark the slot in flight ([`RecordSlot::issue_push`]), answering
    /// the version the slot held before it.
    fn issue_push(&mut self, workspace: &Arc<Workspace>) -> Option<u64> {
        self.mark = Some(recovery::ArmedMark::arm(workspace, &self.session.path));
        self._workspace = Some(Arc::clone(workspace));
        self.slot.issue_push()
    }

    /// A push's step is settled with nothing of it in the store that the
    /// session does not hold: known `NotDone`, or committed. Clears
    /// `in_flight` and disarms the step's mark, the two together.
    fn push_settled(&mut self) {
        self.slot.in_flight = false;
        if let Some(mark) = self.mark.take() {
            mark.disarm();
        }
    }

    /// Take in what a push's step answered ([`RecordSlot::took`]), `before`
    /// the version the slot held before it. Known `NotDone`, the step is
    /// settled and the slot holds that version again; `Unknown`, the slot is
    /// unsettled and the step's mark stays armed. Either is why the step is
    /// not recorded.
    fn took_step(&mut self, ran: PushRan, before: Option<u64>) -> Result<(), NotRecorded> {
        match self.slot.took(ran) {
            Ok(()) => Ok(()),
            Err(Missed::NotDone(error)) => {
                self.push_settled();
                self.slot.recorded_version = before;
                Err(NotRecorded::new(error, self.slot.fault.clone()))
            }
            Err(Missed::Unknown(error)) => {
                self.slot.holds = Holds::Unsettled;
                Err(NotRecorded::new(error, self.slot.fault.clone()))
            }
        }
    }
}

/// A test's hook on the release of a push's hold on its slot, called with
/// the session's path: a field of [`SlotHeld`] declared after its mark and
/// before its guard, so it runs after `SlotHeld`'s own drop and the mark's,
/// and before the guard is released.
#[cfg(test)]
struct AtRelease(Option<(String, ReleaseHook)>);

#[cfg(test)]
impl Drop for AtRelease {
    fn drop(&mut self) {
        if let Some((path, hook)) = self.0.take() {
            hook(&path);
        }
    }
}

/// Where a push's job is. The job moves it from `Queued` to `Preparing` to
/// `Writing` to `Landed`, each only from the one before; the push moves it to
/// `Abandoned` from whatever it holds, at its deadline or when it is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    Queued,
    Preparing,
    Writing,
    Landed,
    Abandoned,
}

/// The one atomic word a push and its job agree on the job's state through
/// ([`JobState`]).
struct JobWord(AtomicU8);

impl JobWord {
    const STATES: [JobState; 5] = [
        JobState::Queued,
        JobState::Preparing,
        JobState::Writing,
        JobState::Landed,
        JobState::Abandoned,
    ];

    fn new() -> Self {
        Self(AtomicU8::new(JobState::Queued as u8))
    }

    /// Move the word from `from` to `to`; false where it holds anything
    /// else, as once the push abandoned the job.
    fn advance(&self, from: JobState, to: JobState) -> bool {
        self.0
            .compare_exchange(from as u8, to as u8, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Abandon the job, answering where it was.
    fn abandon(&self) -> JobState {
        let was = self.0.swap(JobState::Abandoned as u8, Ordering::SeqCst);
        Self::STATES
            .get(usize::from(was))
            .copied()
            .unwrap_or(JobState::Abandoned)
    }
}

/// A push's hold on its job's word: dropped with the push, a push that ended
/// or was cancelled abandons the job, so a job the pool starts later, or one
/// still preparing, writes nothing.
struct Abandon(Arc<JobWord>);

impl Drop for Abandon {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// What a push's job is given, read under the state lock with the slot held.
struct PushJob {
    held: SlotHeld,
    workspace: Arc<Workspace>,
    word: Arc<JobWord>,
    deadline: Instant,
    /// The head the batch is based on: its text, UTF-16 length and version,
    /// and the session's write limit ([`DocState::write_limit`]).
    text: String,
    len16: u64,
    version: u64,
    budget: u64,
    updates: Vec<UpdateJson>,
    /// Whether the pair is current for the head ([`RecordSlot::current`]).
    current: bool,
    /// The record of the next head, its text left for the job to fill
    /// ([`pushed_record`]).
    record: Box<RecoveryRecord>,
}

/// What a push's job ends with.
enum JobEnd {
    /// Nothing was written, and the push is refused for this reason.
    Refused(SlotHeld, PushError),
    /// The push abandoned the job before it landed; nobody reads this.
    Abandoned,
    /// The step ran and landed while the push waited.
    Stepped(Box<Stepped>),
}

/// A push's step that landed: the guard, what the store answered, the
/// version the slot held before the step and the head the batch makes.
struct Stepped {
    held: SlotHeld,
    ran: PushRan,
    before: Option<u64>,
    /// The text the batch makes, where it changed the text.
    text: Option<changes::Applied>,
    updates: Vec<UpdateJson>,
}

/// The store I/O a push's job chose.
enum PushStep {
    /// Append the batch's frame to the slot's own journal.
    Append(Vec<u8>),
    /// Create the journal holding its first frame and the batch's; the
    /// record step where that is not `Done`.
    Create(Vec<u8>),
    /// Publish the record of the next head under a new journal id.
    Record,
}

/// What a push's step answered.
enum PushRan {
    /// The batch's frame appended to the slot's own journal.
    Appended { outcome: Outcome<()>, len: usize },
    /// The journal created holding `len` bytes: its first frame and the
    /// batch's.
    Created { handle: AppendHandle, len: usize },
    /// The record of the next head published; `creation_unknown` where it
    /// follows a creation of the journal whose outcome is not known.
    Recorded {
        wrote: Wrote,
        outcome: Outcome<()>,
        creation_unknown: bool,
    },
}

/// What a frame step answered: one frame appended to the slot's own journal,
/// or a journal of the record's id created holding its first frame and one
/// more, `len` bytes in all. A flush's intent and its withdrawal take one.
enum Framed {
    Appended {
        outcome: Outcome<()>,
        len: usize,
    },
    Created {
        outcome: Outcome<AppendHandle>,
        len: usize,
    },
    /// The journal's creation was not `Done`, and the record that carries
    /// the frame's word was published in its place, as a push's record step
    /// follows a creation that failed: `creation_unknown` where the
    /// creation's outcome is not known.
    Rebased {
        wrote: Wrote,
        outcome: Outcome<()>,
        creation_unknown: bool,
    },
}

/// How a push's step that is not `Done` ended, with its error.
enum Missed {
    /// Nothing of the step reached the store.
    NotDone(String),
    /// The store may hold some or all of it.
    Unknown(String),
}

impl PushJob {
    /// Steps 5a to 5f of a push ([`DocAttachHandle::push`]): advance the head
    /// by the batch, admit the next text, choose the step and build its
    /// bytes, then run it, each stage only while the push still waits for
    /// it. Blocking; it waits for no lock.
    fn run(self) -> JobEnd {
        let Self {
            mut held,
            workspace,
            word,
            deadline,
            text,
            len16,
            version,
            budget,
            updates,
            current,
            mut record,
        } = self;
        if !word.advance(JobState::Queued, JobState::Preparing) {
            return JobEnd::Abandoned;
        }
        #[cfg(test)]
        changes::take_walk_counts();
        let advanced = journal::advance(&text, len16, version, &updates, budget, || {
            #[cfg(test)]
            held.session.push_hooks.between_updates();
            Instant::now() < deadline
        });
        #[cfg(test)]
        held.session
            .push_hooks
            .note_walked(changes::take_walk_counts());
        let mut next = match advanced {
            Ok(Some(advanced)) => match advanced.text {
                changes::Effect::Unchanged => None,
                changes::Effect::Changed(applied) => Some(applied),
            },
            Ok(None) => return JobEnd::Refused(held, PushError::NotRecorded),
            Err(error) => return JobEnd::Refused(held, PushError::Apply(error)),
        };
        let next_text = next.as_ref().map_or(text.as_str(), |applied| &applied.text);
        if !recovery::admits_any_within(budget) && !admitted(&held.session.path, budget, next_text)
        {
            let bytes = next_text.len() as u64;
            return JobEnd::Refused(
                held,
                PushError::Apply(ApplyError::DocTooLarge {
                    bytes,
                    limit: budget,
                }),
            );
        }
        let step = choose_step(&held.slot, current, version, &updates, next_text);
        if Instant::now() >= deadline {
            return JobEnd::Refused(held, PushError::NotRecorded);
        }
        if !word.advance(JobState::Preparing, JobState::Writing) {
            return JobEnd::Abandoned;
        }
        let before = held.issue_push(&workspace);
        let path = held.session.path.clone();
        let ran = match step {
            PushStep::Append(frame) => PushRan::Appended {
                outcome: match &mut held.slot.journal {
                    SlotJournal::Own { handle, .. } => handle.append(&frame),
                    _ => Outcome::NotDone(ChanError::Io(
                        "the slot holds no journal of its own".into(),
                    )),
                },
                len: frame.len(),
            },
            PushStep::Create(first) => {
                match recovery::create_document_journal(&workspace, &path, &first) {
                    Outcome::Done(handle) => PushRan::Created {
                        handle,
                        len: first.len(),
                    },
                    failed => {
                        let creation_unknown = matches!(failed, Outcome::Unknown(_));
                        if let Outcome::NotDone(error) | Outcome::Unknown(error) = failed {
                            tracing::debug!(
                                path,
                                %error,
                                "a document's journal was not created; its record is written"
                            );
                        }
                        let (wrote, outcome) =
                            publish_pushed(&workspace, &mut record, &mut next, text);
                        PushRan::Recorded {
                            wrote,
                            outcome,
                            creation_unknown,
                        }
                    }
                }
            }
            PushStep::Record => {
                let (wrote, outcome) = publish_pushed(&workspace, &mut record, &mut next, text);
                PushRan::Recorded {
                    wrote,
                    outcome,
                    creation_unknown: false,
                }
            }
        };
        if !word.advance(JobState::Writing, JobState::Landed) {
            // The push stopped waiting: what the store holds is not known to
            // it. The guard goes with `in_flight` set and the step's mark
            // armed, so the path is marked, and the next holder of the slot
            // takes the pair as unsettled and a file this step may have left
            // at the journal's name as owed ([`DocSession::step_held`]).
            return JobEnd::Abandoned;
        }
        JobEnd::Stepped(Box::new(Stepped {
            held,
            ran,
            before,
            text: next,
            updates,
        }))
    }

    /// Run the job on the blocking pool and wait for it until its deadline
    /// (step 6 of a push), then abandon it; a caller dropped meanwhile
    /// abandons it too. A job that landed as the deadline came is awaited,
    /// and the commit's clock refuses its step. `Err` where nothing came back
    /// in time.
    async fn landed(self) -> Result<JobEnd, NotRecorded> {
        let (word, deadline) = (Arc::clone(&self.word), self.deadline);
        let _abandon = Abandon(Arc::clone(&word));
        let mut running = tokio::task::spawn_blocking(move || self.run());
        let end = match tokio::time::timeout_at(deadline.into(), &mut running).await {
            Ok(end) => end,
            Err(_) => {
                if word.abandon() != JobState::Landed {
                    return Err(NotRecorded::new(
                        "the step did not land by the deadline",
                        None,
                    ));
                }
                // It landed as the deadline came: its end is on its way, and
                // the commit's clock refuses it.
                running.await
            }
        };
        end.map_err(|error| NotRecorded::new(format!("the step's job failed: {error}"), None))
    }
}

/// The step a push takes over `slot` (step 5d): a delta where the pair is
/// current, the journal is the slot's own or none exists yet, and the
/// batch's frame fits the journal's bounds ([`journal::fits`]), appended or
/// in a new journal of the record's id; else the record step. Builds the
/// frame, which hashes `next_text` within [`journal::HASHED_TEXT_LIMIT`].
fn choose_step(
    slot: &RecordSlot,
    current: bool,
    version: u64,
    updates: &[UpdateJson],
    next_text: &str,
) -> PushStep {
    if !current || matches!(slot.journal, SlotJournal::Foreign) {
        return PushStep::Record;
    }
    let Ok(frame) = journal::batch_frame(version, updates, next_text) else {
        return PushStep::Record;
    };
    match (&slot.journal, &slot.holds) {
        (SlotJournal::Own { bytes, batches, .. }, _)
            if journal::fits(*bytes, *batches, frame.len()) =>
        {
            PushStep::Append(frame)
        }
        (SlotJournal::None { .. }, Holds::Recorded(Recorded { id: Some(id), .. })) => {
            match journal::start(id, version) {
                Ok(mut first) if journal::fits(first.len(), 0, frame.len()) => {
                    first.extend(frame);
                    PushStep::Create(first)
                }
                _ => PushStep::Record,
            }
        }
        _ => PushStep::Record,
    }
}

/// A frame a flush writes into its session's pair: its intent, or the
/// `cancel` that withdraws it.
enum FrameStep {
    /// Append the frame to the slot's own journal.
    Append(Vec<u8>),
    /// Create the journal of the record's id holding its first frame and
    /// this one.
    Create(Vec<u8>),
}

/// The step that writes `frame` into `slot`'s pair, read with `st` under the
/// slot and the state lock: appended to the slot's own journal, or, where
/// `create` says so and no journal is the record's yet, in a new journal of
/// the record's id, within the journal's bounds ([`journal::fits`]). None
/// where the slot is unsettled, or the pair is not current carrying
/// `carried` as its outstanding intent ([`RecordSlot::current_with`]), or
/// the frame does not fit: its writer rebases instead.
fn frame_step(
    slot: &RecordSlot,
    st: &DocState,
    carried: Option<&journal::Intent>,
    frame: Vec<u8>,
    create: bool,
) -> Option<FrameStep> {
    if slot.unsettled() || !slot.current_with(st, carried) {
        return None;
    }
    match (&slot.journal, &slot.holds) {
        (SlotJournal::Own { bytes, batches, .. }, _)
            if journal::fits(*bytes, *batches, frame.len()) =>
        {
            Some(FrameStep::Append(frame))
        }
        (SlotJournal::None { .. }, Holds::Recorded(Recorded { id: Some(id), .. })) if create => {
            let mut first = journal::start(id, st.version).ok()?;
            journal::fits(first.len(), 0, frame.len()).then(|| {
                first.extend(frame);
                FrameStep::Create(first)
            })
        }
        _ => None,
    }
}

/// Publish `record`, the record of the head a push makes, holding that head's
/// text: `next`'s where the batch changed the text, else `head`. The text is
/// moved into the record and back once the store has answered.
fn publish_pushed(
    workspace: &Workspace,
    record: &mut RecoveryRecord,
    next: &mut Option<changes::Applied>,
    head: String,
) -> (Wrote, Outcome<()>) {
    record.authority.content = match next {
        Some(applied) => std::mem::take(&mut applied.text),
        None => head,
    };
    let outcome = recovery::store_reported(workspace, record);
    if let Some(applied) = next {
        applied.text = std::mem::take(&mut record.authority.content);
    }
    (Wrote::of(record), outcome)
}

impl Drop for SlotHeld {
    fn drop(&mut self) {
        let mut st = self.session.lock_state();
        if self.slot.owes(&st) {
            st.recovery_pending = true;
        }
        st.intent_outstanding = self.slot.intent.is_some();
    }
}

/// A test's hold on one step: the next record write or removal, between the
/// capture that decides it and its IO, the next write of a session's file,
/// between the capture that decides it and the write, or the next first
/// attach, between its disk read and its insert. The step says it is there,
/// then waits.
#[cfg(test)]
pub(crate) struct RecordGate {
    pub(crate) entered: tokio::sync::oneshot::Sender<()>,
    pub(crate) release: tokio::sync::oneshot::Receiver<()>,
}

/// A test's hold on the IO of the next record write or removal, inside the
/// blocking job that does it: the job says it is there, waits for its
/// release (within a bound, so a test that never releases it still ends),
/// then says when its IO has landed.
#[cfg(test)]
pub(crate) struct StoreGate {
    pub(crate) entered: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
    pub(crate) landed: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
impl StoreGate {
    /// Inside the blocking job, before its IO.
    pub(crate) fn hold(&self) {
        let _ = self.entered.send(());
        let _ = self.release.recv_timeout(Duration::from_secs(10));
    }

    /// Inside the blocking job, once its IO has landed.
    pub(crate) fn landed(&self) {
        let _ = self.landed.send(());
    }
}

/// A test's ends of a [`StoreGate`] inside the next write of a session's
/// file: the write says it is there, waits for its release, and says when
/// its job has ended. Its waits block the calling worker, so a test that
/// uses it runs on a multi-threaded runtime.
#[cfg(test)]
pub(crate) struct HeldWrite {
    entered: std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    landed: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl HeldWrite {
    pub(crate) fn new() -> (Self, StoreGate) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        (
            Self {
                entered,
                release,
                landed,
            },
            StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            },
        )
    }

    /// Whether the write reached its gate within ten seconds.
    pub(crate) fn entered(&self) -> bool {
        tokio::task::block_in_place(|| self.entered.recv_timeout(Duration::from_secs(10)).is_ok())
    }

    /// Let the write go, and say whether its job ended within ten seconds.
    pub(crate) fn release_and_end(&self) -> bool {
        let _ = self.release.send(());
        tokio::task::block_in_place(|| self.landed.recv_timeout(Duration::from_secs(10)).is_ok())
    }
}

/// Whether `lock` is free within five seconds: a job that owns its guard
/// keeps it until the job's output is dropped.
#[cfg(test)]
pub(crate) async fn io_free(lock: &tokio::sync::Mutex<()>) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while lock.try_lock().is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// A session's `io_lock`, for a test outside this module that waits for it.
#[cfg(test)]
impl DocSession {
    pub(crate) fn test_io_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.io_lock
    }
}

/// Flush `session` until it holds no unwritten text, folding in a disk
/// observation as soon as it is seen, as the flusher and the reconciler do
/// over their ticks: what a session's next flush comes to. A conflicted
/// session writes nothing, so it stays as it is.
#[cfg(test)]
pub(crate) async fn settle(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
) {
    for _ in 0..4 {
        let observed = {
            let mut st = session.lock_state();
            st.session_state
                .content_observation_mut()
                .map(|seen| {
                    *seen = Instant::now()
                        .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
                        .unwrap();
                })
                .is_some()
        };
        if observed {
            reconcile_session(session, workspace).await;
        }
        if !session.holds_unwritten_text() {
            return;
        }
        flush_session(session, workspace, self_writes).await;
    }
}

struct AttachSink {
    outbox: Outbox,
    window_id: String,
}

/// The sending half of one attachment's frame stream, counting the frames
/// queued to it from its registration on: a frame's position in the stream
/// is the count right after it is queued. Every frame goes through
/// [`Outbox::send`] under the session's state lock, so a count read under
/// that lock is exact as of the last frame queued.
struct Outbox {
    tx: mpsc::UnboundedSender<String>,
    queued: Arc<AtomicU64>,
}

impl Outbox {
    fn new(tx: mpsc::UnboundedSender<String>) -> Self {
        Self {
            tx,
            queued: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Queue `frame` and count it. A send only fails when the pump died, and
    /// its handle drop cleans the attach up; such a frame is not queued and
    /// not counted.
    fn send(&self, frame: String) {
        if self.tx.send(frame).is_ok() {
            self.queued.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct CursorPos {
    window_id: String,
    anchor: u64,
    head: u64,
    version: u64,
}

struct LoggedUpdate {
    client_id: String,
    changes: ChangeSetJson,
    /// Approximate wire cost, counted against `DOC_LOG_MAX_BYTES`.
    cost: usize,
}

/// The update that turns `old` into `new` for `client_id`: its line hunks
/// (`ChangedLines::hunks`) when the diff fits `budget`, they cost at most
/// `HUNKS_COST_FACTOR` times the one span over the same changed lines
/// (`ChangedLines::span`), and the log holds them whenever it holds the one
/// span; otherwise that one span. Both replace whole lines. The span's cost
/// is counted without building it, so it is built only when it is the
/// update. An update the log cannot hold evicts itself and every update
/// before it, and a client one version behind then needs a snapshot.
fn synthetic_changes(old: &str, new: &str, client_id: &str, budget: DiffBudget) -> ChangeSetJson {
    #[cfg(test)]
    run_diff_hook(client_id);
    let lines = ChangedLines::of(old, new);
    let Some(hunks) = lines.hunks(budget) else {
        return lines.span();
    };
    let (hunks_cost, span_cost) = (changeset_cost(&hunks), lines.span_cost());
    let fits_log = |cost: usize| cost + client_id.len() <= DOC_LOG_MAX_BYTES;
    if hunks_cost > HUNKS_COST_FACTOR * span_cost || (!fits_log(hunks_cost) && fits_log(span_cost))
    {
        lines.span()
    } else {
        hunks
    }
}

/// A change set computed off the state lock for the authority at `version`.
/// A commit uses it only while the authority is still at that version.
struct Prepared {
    version: u64,
    changes: ChangeSetJson,
}

/// What a disk fold is computed from: the authority's version, the durable
/// baseline and the dirty flag. A fold computed off the state lock is
/// committed only while the session still holds all three.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FoldKey {
    version: u64,
    baseline: u64,
    dirty: bool,
}

impl FoldKey {
    fn of(st: &DocState) -> Self {
        Self {
            version: st.version,
            baseline: st.baseline.content_hash,
            dirty: st.session_state.is_dirty(),
        }
    }
}

/// A disk fold computed off the state lock from the session at `key`.
struct PreparedFold {
    key: FoldKey,
    fold: DiskFold,
}

/// What folding a disk text into the session does.
enum DiskFold {
    /// Adopt the disk text, with the change set that turns the authority
    /// into it when they differ.
    Adopt(Option<ChangeSetJson>),
    /// Take the three-way merge of the dirty authority and the disk text.
    Merged(MergedText),
    /// Retain both sides and ask.
    Conflict,
}

/// A merged text and, when it differs from the authority, the change set
/// that turns the authority into it.
struct MergedText {
    text: String,
    changes: Option<ChangeSetJson>,
}

impl MergedText {
    fn new(authority: &str, text: String, budget: DiffBudget) -> Self {
        let changes =
            (text != authority).then(|| synthetic_changes(authority, &text, DISK_CLIENT, budget));
        Self { text, changes }
    }
}

/// How `disk` folds into the authority: a clean session adopts it, and a
/// dirty one, whose last durable text is `dirty_baseline`, takes the
/// three-way merge within `merge` or, on overlapping edits or past that
/// budget, the conflict. The update that turns the authority into what it
/// takes is diffed within `diff`.
fn plan_disk_fold(
    authority: &str,
    disk: &str,
    dirty_baseline: Option<&str>,
    merge: DiffBudget,
    diff: DiffBudget,
) -> DiskFold {
    match dirty_baseline {
        Some(baseline) if disk != authority => {
            match merge_text_snapshots(baseline, authority, disk, merge) {
                Some(merged) => {
                    DiskFold::Merged(MergedText::new(authority, normalize_lf(merged), diff))
                }
                None => DiskFold::Conflict,
            }
        }
        _ => DiskFold::Adopt(
            (disk != authority).then(|| synthetic_changes(authority, disk, DISK_CLIENT, diff)),
        ),
    }
}

struct DocState {
    /// Authority text. Invariants: valid UTF-8 (a `String`) and no
    /// larger than `write_budget`.
    text: String,
    /// Semantic cap derived from the last durable file size. Legacy
    /// oversized text may shrink but cannot grow.
    write_budget: u64,
    /// Cached UTF-16 length of `text`, kept incrementally.
    len16: u64,
    /// Count of accepted updates since session creation.
    version: u64,
    /// Updates for versions `[log_base, version)`, oldest first.
    log: VecDeque<Arc<LoggedUpdate>>,
    log_base: u64,
    log_bytes: usize,
    attaches: HashMap<u64, AttachSink>,
    cursors: HashMap<u64, CursorPos>,
    /// Explicit lifecycle state. Disk observations preserve the
    /// independent dirty clock; conflicts retain all three inputs and
    /// pause automatic writes.
    session_state: SessionState,
    /// Last content known to have reached disk. This remains unchanged
    /// while observations or conflicts are pending, preserving the
    /// common ancestor for three-way merges.
    baseline: DurableBaseline,
    /// Skip the debounce on the next flusher pass (detach, forced
    /// flush).
    flush_now: bool,
    /// A rebase or an invalidation of the session's pair is owed, or may
    /// be: an edit or a change of state since the last record step's
    /// capture, or a slot that owes a step ([`RecordSlot`]). A step's capture
    /// clears this under the state lock before its I/O, so a push or a
    /// change landing meanwhile stays owed, and the step sets it again when
    /// it lets go of the slot while the slot owes anything.
    recovery_pending: bool,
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
    /// included: a page waiting on its save hears it at once.
    flush_failures: u32,
    /// The error of the last failed flush, while failures persist. An
    /// attach's answer restates it, so a page that attaches or resumes
    /// meanwhile hears that the file lacks the text.
    last_flush_error: Option<String>,
    /// Hashes of content this session itself put on (or adopted from)
    /// disk. A reconcile read matching the ring is our own bytes under
    /// a re-stamped mtime, never an external edit.
    disk_echo: DiskEchoRing,
    /// When the last attach that was answered with a snapshot was
    /// registered. A changed classic write that arrived before that instant
    /// is refused; see `apply_http_replace`.
    snapshot_fence: Option<Instant>,
    /// While a move of the file holds the session, from the move's write to
    /// its settle: the state the move's removed mark replaced, which the
    /// settle puts back where the rename failed ([`Leaving`]). A push
    /// meanwhile is refused `moving`, not `removed`, so its page dials again
    /// and meets the settled session rather than take its file for gone.
    move_mark: Option<SessionState>,
    /// The bytes an overwrite's look found in the file, which its forced
    /// flush expects there in place of the baseline's: the write replaces
    /// the file only while it still holds them, at the time the conflict
    /// names, so a write that kept the file's time is not written over.
    /// Taken by the next flush, the overwrite's own.
    overwrite_over: Option<String>,
    /// Whether the record slot holds an outstanding intent ([`SlotIntent`]),
    /// as the slot's last holder left it: written under the slot and this
    /// lock where a [`SlotHeld`] lets go, and read by the flusher's pass
    /// without the slot, which settles such a session on every tick.
    intent_outstanding: bool,
}

impl DocState {
    /// The disk is in step again: no failure to report or restate.
    fn clear_flush_failures(&mut self) {
        self.flush_failures = 0;
        self.last_flush_error = None;
    }

    /// The largest text the session admits from a push or a whole-text
    /// write, and the limit a classic write is told ([`DocSession::http_write_view`]):
    /// the session's write budget.
    fn write_limit(&self) -> u64 {
        self.write_budget
    }
}

/// A registered attachment. Dropping it detaches: the outbox and
/// cursor are removed (peers see `cursor-gone`), and the last drop
/// stamps the detach time and requests a prompt flush.
pub struct DocAttachHandle {
    registry: Arc<DocRegistry>,
    session: Arc<DocSession>,
    attach_id: u64,
    frames: Option<mpsc::UnboundedReceiver<String>>,
    /// The count of this attachment's [`Outbox`], read under the session's
    /// state lock.
    queued: Arc<AtomicU64>,
}

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    /// Path validation or the seeding disk read failed (missing file,
    /// not editable text, non-UTF-8, oversized, ...).
    #[error(transparent)]
    Workspace(#[from] ChanError),
    #[error("doc session read task failed: {0}")]
    Task(String),
    /// The document's recovery record would not fit its budget, so the
    /// session could not keep its unsaved text across a restart. The route
    /// answers `doc-too-large`, which stops the page's live editing.
    #[error(
        "this document is too large to keep a recovery copy of its unsaved text; \
         it is edited without live editing"
    )]
    RecordTooLarge,
}

/// A push the route must answer with an `error` frame and close the
/// attachment. A stale base version is NOT an error (the session
/// answers `push-stale` itself). Every variant refuses the batch whole:
/// nothing of it is committed, logged or fanned.
#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("reserved client id {0:?}")]
    ReservedClientId(String),
    #[error(transparent)]
    Apply(#[from] ApplyError),
    #[error("session closed")]
    Closed,
    /// The push names a session object other than the one this attachment
    /// is bound to: its base version was read from another object.
    #[error("the push names another session object")]
    WrongEpoch,
    /// A storage reset is under way: the registry takes no edit until it
    /// ends, so nothing enters between its flush check and its close. The
    /// page keeps the edit and sends it again once it can attach.
    #[error("the workspace is being reset; the edit was not applied and is sent again later")]
    Resetting,
    /// The session is in the removed state: its file is gone, and it takes no
    /// edit until a file is back at the path, put there by a classic write
    /// that creates it (Save here) or by another program. An edit taken now
    /// would be text the file lacks, which a flush would write as the file
    /// again with nobody asked. The page keeps the edit as unsaved text.
    #[error("the file is gone; the edit was not applied, and none is until the file is back")]
    Removed,
    /// A move of the file holds the session, from the move's write to its
    /// settle ([`DocRegistry::write_for_move`]), and it takes no edit then.
    /// The refusal passes: the page keeps the edit and dials again, and the
    /// dial waits for the move and meets the session as the move left it,
    /// the same session at the path where the rename failed and a removed
    /// one where the file went.
    #[error("the file is being moved; the edit was not applied and is sent again later")]
    Moving,
    /// The push was not recorded in the editor-session store by its deadline,
    /// or what the store holds of it is not known, so it was not committed.
    /// Unlike every other refusal it may follow a step's I/O, and the store
    /// may hold the push: the page keeps its batch, dials again and judges it
    /// by what the server then holds.
    #[error("the edit was not recorded, so it was not applied")]
    NotRecorded,
}

/// Why a whole-text write of a document applied nothing, beside the answers
/// the session's judgment of it gives ([`DocSession::apply_http_replace`]).
#[derive(Debug, thiserror::Error)]
pub(crate) enum HttpWriteError {
    /// The text the write makes is over the session's write limit, or its
    /// record over itself would not fit in its worst shape: refused before
    /// any I/O.
    #[error(transparent)]
    Apply(#[from] ApplyError),
    /// The write was not recorded, so nothing of it was applied: its record
    /// slot was not taken by its deadline, the slot's repair was not done
    /// (it failed, or did not end by the deadline), or its step did not
    /// commit. Once its step's I/O began the store may hold it, so no
    /// judgment's own answer is given, and the write is not judged again by
    /// anything else that holds its path.
    #[error("the write was not recorded, so it was not applied")]
    Unrecorded,
}

/// Why a step that carries new text was not recorded, for the log: what
/// ended it, and the first error its slot noted since its last publication
/// or removal that was `Done`.
struct NotRecorded {
    why: String,
    fault: Option<String>,
}

impl NotRecorded {
    fn new(why: impl Into<String>, fault: Option<String>) -> Self {
        Self {
            why: why.into(),
            fault,
        }
    }
}

/// Where a reconnecting client asks to resume: the version it has
/// confirmed and, when it holds one, the id of the session object that
/// issued that version.
#[derive(Clone, Copy, Debug)]
pub struct Resume<'a> {
    pub version: u64,
    pub epoch: Option<&'a str>,
}

/// Mint a session object's id: 128 bits from the operating system's
/// generator, as 32 lowercase hex digits.
fn mint_epoch() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!("{:032x}", u128::from_be_bytes(bytes))
}

/// Normalize CRLF and lone CR to LF. Every text ingress point (the
/// session-creation seed, the reconciler's disk read and a classic write's
/// body) passes through here, so the authority text never contains `\r`: CodeMirror
/// LF-normalizes on input, and a `\r` reaching a client would desync
/// its length accounting into an error/close/resnapshot cycle. The
/// conversion is NOT proactively flushed; it lands on disk with the
/// first real edit's flush, matching the classic save path's
/// LF-converts-on-first-save semantics.
fn normalize_lf(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// The hash a document conflict holds of a file's text: of the text with
/// its line ends folded, as the reconcile takes the file in.
fn document_disk_hash(text: &str) -> u64 {
    content_hash(&normalize_lf(text.to_string()))
}

/// Merge an external snapshot with the live authority from their last
/// durable ancestor. The line-oriented pass is cheap and produces the
/// least surprising result for ordinary prose. If both sides touched
/// different positions on the same line, retry with one Unicode scalar
/// per synthetic line so independent in-line edits still commute.
///
/// The scalar pass is deliberately still a diff3: edits to the same
/// scalar range remain a retained conflict instead of picking a winner.
///
/// Each pass diffs the ancestor against both sides and runs only when both
/// diffs fit `budget`; past it the edits stay a retained conflict, so a
/// merge too costly to run asks the user instead of losing either side.
fn merge_text_snapshots(
    ancestor: &str,
    authority: &str,
    disk: &str,
    budget: DiffBudget,
) -> Option<String> {
    const SCALAR_MERGE_MAX_CHANGED_SCALARS: usize = 256 * 1024;

    if authority == disk {
        return Some(authority.to_string());
    }
    if ancestor == authority {
        return Some(disk.to_string());
    }
    if ancestor == disk {
        return Some(authority.to_string());
    }
    if !changes::line_diff_fits(ancestor, authority, budget)
        || !changes::line_diff_fits(ancestor, disk, budget)
    {
        return None;
    }
    if let Ok(merged) = diffy::merge(ancestor, authority, disk) {
        return Some(merged);
    }

    // Strip context shared by all three snapshots before scalar expansion.
    // This keeps a localized same-line edit cheap even in a large document,
    // while a truly huge divergent span stays a retained conflict instead of
    // allocating millions of synthetic lines on the reconciler.
    let prefix_len = ancestor
        .chars()
        .zip(authority.chars())
        .zip(disk.chars())
        .take_while(|((ancestor, authority), disk)| ancestor == authority && ancestor == disk)
        .map(|((scalar, _), _)| scalar.len_utf8())
        .sum::<usize>();
    let ancestor_tail = &ancestor[prefix_len..];
    let authority_tail = &authority[prefix_len..];
    let disk_tail = &disk[prefix_len..];
    let suffix_len = ancestor_tail
        .chars()
        .rev()
        .zip(authority_tail.chars().rev())
        .zip(disk_tail.chars().rev())
        .take_while(|((ancestor, authority), disk)| ancestor == authority && ancestor == disk)
        .map(|((scalar, _), _)| scalar.len_utf8())
        .sum::<usize>();
    let ancestor_core = &ancestor_tail[..ancestor_tail.len() - suffix_len];
    let authority_core = &authority_tail[..authority_tail.len() - suffix_len];
    let disk_core = &disk_tail[..disk_tail.len() - suffix_len];
    let changed_scalars = ancestor_core
        .chars()
        .count()
        .checked_add(authority_core.chars().count())?
        .checked_add(disk_core.chars().count())?;
    if changed_scalars > SCALAR_MERGE_MAX_CHANGED_SCALARS {
        return None;
    }
    if !changes::scalar_diff_fits(ancestor_core, authority_core, budget)
        || !changes::scalar_diff_fits(ancestor_core, disk_core, budget)
    {
        return None;
    }

    let encoded_ancestor = encode_scalar_lines(ancestor_core);
    let encoded_authority = encode_scalar_lines(authority_core);
    let encoded_disk = encode_scalar_lines(disk_core);
    let encoded_merged = diffy::merge(&encoded_ancestor, &encoded_authority, &encoded_disk).ok()?;
    let merged_core = decode_scalar_lines(&encoded_merged)?;
    let mut merged = String::with_capacity(prefix_len + merged_core.len() + suffix_len);
    merged.push_str(&ancestor[..prefix_len]);
    merged.push_str(&merged_core);
    merged.push_str(&ancestor_tail[ancestor_tail.len() - suffix_len..]);
    Some(merged)
}

fn encode_scalar_lines(text: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(text.chars().count().saturating_mul(7));
    for scalar in text.chars() {
        writeln!(&mut encoded, "{:06x}", scalar as u32)
            .expect("writing a Unicode scalar into a String cannot fail");
    }
    encoded
}

fn decode_scalar_lines(encoded: &str) -> Option<String> {
    if !encoded.is_empty() && !encoded.ends_with('\n') {
        return None;
    }
    let mut decoded = String::with_capacity(encoded.len() / 7);
    for token in encoded.lines() {
        if token.len() != 6 {
            return None;
        }
        decoded.push(char::from_u32(u32::from_str_radix(token, 16).ok()?)?);
    }
    Some(decoded)
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Serialization of the doc wire frames cannot fail: every shape is
/// string-keyed plain data. The pin tests in routes/doc.rs would catch
/// a change that breaks this before it could panic here.
fn serialize(frame: &ServerFrame) -> String {
    serde_json::to_string(frame).expect("serialize doc server frame")
}

fn updates_frame<'a>(
    epoch: &str,
    base: u64,
    entries: impl Iterator<Item = &'a Arc<LoggedUpdate>>,
) -> String {
    let updates = entries
        .map(|e| UpdateJson {
            client_id: e.client_id.clone(),
            changes: e.changes.clone(),
        })
        .collect();
    serialize(&ServerFrame::Updates {
        version: base,
        epoch: epoch.to_string(),
        updates,
    })
}

fn snapshot_frame(session: &DocSession, st: &DocState) -> String {
    let cursors = st
        .cursors
        .iter()
        .map(|(id, c)| PeerCursor {
            id: *id,
            w: c.window_id.clone(),
            anchor: c.anchor,
            head: c.head,
            version: c.version,
        })
        .collect();
    serialize(&ServerFrame::Snapshot {
        path: session.path.clone(),
        version: st.version,
        epoch: session.epoch.clone(),
        doc: st.text.clone(),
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

fn flush_frame(st: &DocState) -> String {
    serialize(&ServerFrame::Flush {
        dirty: st.session_state.is_dirty(),
        mtime_ns: st.flushed_mtime_ns.map(|n| n.to_string()),
        size: st.flushed_size,
        error: None,
    })
}

/// The `conflict` frame that tells pages the session holds `conflict`, by
/// its disk side's time and name: the time and the name an overwrite names.
fn held_conflict_frame(conflict: &SessionConflict) -> String {
    serialize(&ServerFrame::Conflict {
        active: true,
        disk_mtime_ns: conflict.disk_mtime_ns.map(|n| n.to_string()),
        disk_side: Some(conflict.disk_side()),
    })
}

/// The `conflict` frame that tells pages the session's conflict ended, with
/// the file's time where it names one.
fn ended_conflict_frame(disk_mtime_ns: Option<i64>) -> String {
    serialize(&ServerFrame::Conflict {
        active: false,
        disk_mtime_ns: disk_mtime_ns.map(|n| n.to_string()),
        disk_side: None,
    })
}

impl DocState {
    fn fan(&self, json: &str) {
        for sink in self.attaches.values() {
            sink.outbox.send(json.to_owned());
        }
    }

    fn fan_except(&self, skip: u64, json: &str) {
        for (id, sink) in &self.attaches {
            if *id != skip {
                sink.outbox.send(json.to_owned());
            }
        }
    }

    fn send_to(&self, id: u64, json: String) {
        if let Some(sink) = self.attaches.get(&id) {
            sink.outbox.send(json);
        }
    }

    fn mark_dirty(&mut self) {
        self.session_state.mark_dirty(self.version);
    }

    /// Move the session to `state`, answering the state it left. Every
    /// change of state leaves the session's record due (`recovery_pending`),
    /// under this state lock: the record still holds the state the session
    /// left until a record step writes or removes it, so a caller dropped
    /// before its own record step (a cancelled request) leaves that to the
    /// flusher's next tick, and the reaper leaves the session until then.
    fn set_session_state(&mut self, state: SessionState) -> SessionState {
        self.recovery_pending = true;
        std::mem::replace(&mut self.session_state, state)
    }

    /// A flush wrote every edit it captured: the session is dirty no more,
    /// and its record is due, as for any change of state.
    fn clear_after_flush(&mut self) {
        self.session_state.clear_after_flush();
        self.recovery_pending = true;
    }

    fn append_log(&mut self, entry: Arc<LoggedUpdate>) {
        self.version += 1;
        self.log_bytes += entry.cost;
        self.log.push_back(entry);
        while self.log.len() > DOC_LOG_MAX_UPDATES || self.log_bytes > DOC_LOG_MAX_BYTES {
            let Some(evicted) = self.log.pop_front() else {
                break;
            };
            self.log_base += 1;
            self.log_bytes -= evicted.cost;
        }
    }
}

impl DocSession {
    fn new(path: &str, text: String, stat: &FileStat) -> Self {
        let len16 = changes::utf16_len(&text);
        let baseline = DurableBaseline {
            content_hash: content_hash(&text),
            content: text.clone(),
            mtime_ns: stat.mtime_ns,
            authority_version: 0,
            // The seed is newline normalised; a CRLF file does not
            // match it byte for byte.
            verbatim: false,
        };
        // The seed is disk-adopted content: a stale read serving it
        // back later must count as an echo, not an external edit.
        let mut disk_echo = DiskEchoRing::new();
        disk_echo.note_adopted(content_hash(&text));
        Self {
            path: path.to_string(),
            epoch: mint_epoch(),
            state: Mutex::new(DocState {
                text,
                write_budget: semantic_write_budget(Some(stat.size)),
                len16,
                version: 0,
                log: VecDeque::new(),
                log_base: 0,
                log_bytes: 0,
                attaches: HashMap::new(),
                cursors: HashMap::new(),
                session_state: SessionState::Clean,
                baseline,
                flush_now: false,
                recovery_pending: false,
                flushed_mtime_ns: stat.mtime_ns,
                flushed_size: stat.mtime_ns.map(|_| stat.size),
                flush_epoch_version: 0,
                flush_failures: 0,
                last_flush_error: None,
                disk_echo,
                snapshot_fence: None,
                move_mark: None,
                overwrite_over: None,
                intent_outstanding: false,
            }),
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            record_slot: Arc::new(tokio::sync::Mutex::new(RecordSlot::absent())),
            #[cfg(test)]
            fail_after_preflight: AtomicBool::new(false),
            #[cfg(test)]
            off_lock_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            off_lock_gate: Mutex::new(None),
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
            #[cfg(test)]
            push_hooks: PushHooks::default(),
        }
    }

    /// The session `record` and the disk settle on, and how it settled. Its
    /// record step is due at the flusher's next tick whatever state it
    /// settled in, and that tick takes what is owed: a pair that is not
    /// current for the settled state (a conflict the record does not hold,
    /// a record that names no journal) is rebased, a record the load left
    /// under a session that settled clean is removed, and a pair that is
    /// current is left as it is.
    fn from_recovery(
        path: &str,
        disk: Option<(String, FileStat)>,
        unreadable_disk: Option<(u64, Option<i64>)>,
        record: RecoveryRecord,
    ) -> Result<(Self, Settled), String> {
        #[cfg(test)]
        crate::collab_sessions::worked_on::note(path);
        let (mut session, settled) = Self::settle_recovery(path, disk, unreadable_disk, record)?;
        session
            .state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .recovery_pending = true;
        Ok((session, settled))
    }

    /// Settle `record`, whose authority is the text and version the pair
    /// replays to, against the disk: the file read (`disk`), the marker of
    /// one present but unreadable as text, or neither for a file that is
    /// gone.
    fn settle_recovery(
        path: &str,
        disk: Option<(String, FileStat)>,
        unreadable_disk: Option<(u64, Option<i64>)>,
        record: RecoveryRecord,
    ) -> Result<(Self, Settled), String> {
        // `normalize_lf` rewrites nothing exactly when the raw bytes hold no
        // `\r`, so that one predicate also answers whether the normalized text
        // is still byte-for-byte the file. Captured here because the raw string
        // is consumed by the normalization.
        let (disk_text, disk_stat, disk_verbatim) = match disk {
            Some((text, stat)) => {
                let verbatim = !text.contains('\r');
                (normalize_lf(text), Some(stat), verbatim)
            }
            None => (String::new(), None, false),
        };
        let disk_mtime_ns = disk_stat
            .as_ref()
            .and_then(|stat| stat.mtime_ns)
            .or_else(|| unreadable_disk.and_then(|(_, mtime_ns)| mtime_ns));
        let disk_present = disk_stat.is_some();
        let authority = normalize_lf(record.authority.content);
        let baseline_content = normalize_lf(record.baseline.content);
        let baseline_hash = content_hash(&baseline_content);
        if baseline_hash != record.baseline.content_hash {
            return Err("document recovery baseline hash mismatch".into());
        }
        if record.baseline.authority_version > record.authority.version {
            return Err("document recovery baseline version is ahead of authority".into());
        }
        if authority.len() as u64 > record.authority.write_budget {
            return Err("document recovery authority exceeds its write budget".into());
        }

        let disk_hash = if disk_present {
            content_hash(&disk_text)
        } else if let Some((version, _)) = unreadable_disk {
            version
        } else {
            content_hash(REMOVED_DISK_MARKER)
        };
        let mut version = record.authority.version;
        let mut authority = authority;
        let mut write_budget = record.authority.write_budget;
        let mut baseline = DurableBaseline {
            content: baseline_content,
            content_hash: baseline_hash,
            mtime_ns: record.baseline.mtime_ns,
            authority_version: record.baseline.authority_version,
            // A restored record does not carry the raw disk bytes.
            verbatim: false,
        };
        let disk_budget = disk_stat
            .as_ref()
            .map(|stat| semantic_write_budget(Some(stat.size)));
        // An outside edit made while the server was down is merged as the
        // live session merges it (`merge_disk`), with its guards: a file
        // that is present, an empty read that is not the baseline never
        // merged, and a result within the file's write budget. The merged
        // text and the disk it takes as its baseline are admitted besides,
        // since the session will hold them: a merge either would not fit a
        // record of is not taken, and the record enters the conflict.
        let merged = match &record.lifecycle {
            RecoveryState::Dirty
                if disk_present
                    && disk_text != authority
                    && disk_text != baseline.content
                    && !disk_text.is_empty() =>
            {
                merge_text_snapshots(
                    &baseline.content,
                    &authority,
                    &disk_text,
                    DiffBudget::OffLock,
                )
                .map(normalize_lf)
                .filter(|merged| {
                    disk_budget.is_some_and(|budget| {
                        merged.len() as u64 <= budget
                            && admitted(path, budget, merged)
                            && admitted(path, budget, &disk_text)
                    })
                })
            }
            _ => None,
        };
        if let Some(merged) = merged {
            // The merged text is new to every page, so it is numbered past
            // the record and the log starts there: a resume at the record's
            // version, naming no object, gets the snapshot. The disk the
            // merge read is the new baseline, so the session never holds the
            // disk's time with a baseline the disk no longer has, and the
            // flusher's compare-and-swap checks the bytes it merged.
            let stat = disk_stat.as_ref().expect("a merge needs the disk");
            version += 1;
            baseline = DurableBaseline {
                content: disk_text.clone(),
                content_hash: disk_hash,
                mtime_ns: stat.mtime_ns,
                authority_version: version,
                verbatim: disk_verbatim,
            };
            write_budget = semantic_write_budget(Some(stat.size));
            tracing::info!(
                path = %path,
                "document recovery merged an outside edit made while the server was down"
            );
            #[cfg(test)]
            load_merges::note(path);
            let (session_state, settled) = if merged == disk_text {
                (SessionState::Clean, Settled::Clean)
            } else {
                let held = if merged == authority {
                    Settled::Held
                } else {
                    Settled::Merged
                };
                let since = Instant::now();
                (SessionState::Dirty { since }, held)
            };
            authority = merged;
            let session = Self::recovered(
                path,
                authority,
                version,
                write_budget,
                session_state,
                baseline,
                disk_hash,
                disk_mtime_ns,
                disk_stat.as_ref().map(|stat| stat.size),
            );
            return Ok((session, settled));
        }
        let session_state = match record.lifecycle {
            RecoveryState::Clean if disk_present => {
                let stat = disk_stat.as_ref().expect("present disk has stat");
                return Ok((Self::new(path, disk_text, stat), Settled::Clean));
            }
            RecoveryState::Clean => {
                return Err("document recovery is clean but the source file is missing".into())
            }
            RecoveryState::Dirty if disk_present && disk_text == authority => SessionState::Clean,
            RecoveryState::Dirty if disk_present && disk_text == baseline.content => {
                SessionState::Dirty {
                    since: Instant::now(),
                }
            }
            RecoveryState::Dirty => SessionState::Conflicted(SessionConflict {
                id: format!("doc-{}", NEXT_CONFLICT_ID.fetch_add(1, Ordering::Relaxed)),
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
                    return Err("document recovery conflict version mismatch".into());
                }
                let collapsed = if disk_present && disk_text == authority {
                    Some(("clean", SessionState::Clean))
                } else if disk_present && disk_text == baseline.content {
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
                        "document recovery conflict matches live disk"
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
            RecoveryState::Removed if disk_present => {
                let stat = disk_stat.as_ref().expect("present disk has stat");
                return Ok((Self::new(path, disk_text, stat), Settled::Clean));
            }
            RecoveryState::Removed => {
                return Err("document recovery source file is still missing".into());
            }
        };

        let clean = matches!(session_state, SessionState::Clean);
        let baseline = if clean {
            // The file holds the text, so the session's write budget is the
            // file's, as one built from the file has: the record's may be
            // larger, and a push back up to it would be acknowledged and
            // could never be written.
            write_budget = disk_budget.unwrap_or(write_budget);
            DurableBaseline {
                content: disk_text.clone(),
                content_hash: disk_hash,
                mtime_ns: disk_mtime_ns,
                authority_version: version,
                verbatim: disk_verbatim,
            }
        } else {
            baseline
        };
        let session = Self::recovered(
            path,
            authority,
            version,
            write_budget,
            session_state,
            baseline,
            disk_hash,
            disk_mtime_ns,
            disk_stat.as_ref().map(|stat| stat.size),
        );
        Ok((session, if clean { Settled::Clean } else { Settled::Held }))
    }

    /// The object `from_recovery` settled on.
    #[allow(clippy::too_many_arguments)]
    fn recovered(
        path: &str,
        authority: String,
        version: u64,
        write_budget: u64,
        session_state: SessionState,
        baseline: DurableBaseline,
        disk_hash: u64,
        disk_mtime_ns: Option<i64>,
        disk_size: Option<u64>,
    ) -> Self {
        let mut disk_echo = DiskEchoRing::new();
        disk_echo.note_written(baseline.content_hash);
        disk_echo.note_adopted(disk_hash);
        Self {
            path: path.to_string(),
            // A new id, never the record's: the record holds none, and it
            // can be behind what the object it was written by issued.
            epoch: mint_epoch(),
            state: Mutex::new(DocState {
                len16: changes::utf16_len(&authority),
                text: authority,
                write_budget,
                version,
                log: VecDeque::new(),
                log_base: version,
                log_bytes: 0,
                attaches: HashMap::new(),
                cursors: HashMap::new(),
                session_state,
                baseline,
                flush_now: false,
                recovery_pending: false,
                flushed_mtime_ns: disk_mtime_ns,
                flushed_size: disk_mtime_ns.and(disk_size),
                flush_epoch_version: version,
                flush_failures: 0,
                last_flush_error: None,
                disk_echo,
                snapshot_fence: None,
                move_mark: None,
                overwrite_over: None,
                intent_outstanding: false,
            }),
            attach_count: AtomicUsize::new(0),
            detached_at: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            record_slot: Arc::new(tokio::sync::Mutex::new(RecordSlot::absent())),
            #[cfg(test)]
            fail_after_preflight: AtomicBool::new(false),
            #[cfg(test)]
            off_lock_probe: std::sync::Mutex::new(None),
            #[cfg(test)]
            off_lock_gate: Mutex::new(None),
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
            #[cfg(test)]
            push_hooks: PushHooks::default(),
        }
    }

    /// The record this session's state calls for, under a new journal id
    /// ([`record_of`]). Clears `recovery_pending`: the caller writes or
    /// removes under the record slot, so a later change stays pending for
    /// the next capture.
    fn record_capture(&self) -> Option<RecoveryRecord> {
        let mut st = self.lock_state();
        let _ = std::mem::take(&mut st.recovery_pending);
        record_of(&self.path, &st).map(|record| record.with_journal(journal::new_id()))
    }

    /// Whether this session's record, with its text in both copies, fits the
    /// record budget in the record's worst shape ([`recovery::fits`]): with
    /// a journal id, an intent and a conflict, every number at its longest.
    /// Sized without writing.
    fn record_fits(&self) -> bool {
        let st = self.lock_state();
        recovery::fits(&RecoveryRecord::new(
            RecoveryKind::Document,
            self.path.clone(),
            RecoveryAuthority {
                content: st.text.clone(),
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
            RecoveryState::Dirty,
        ))
    }

    /// The record step of every caller but the flusher's tick: the record
    /// of the session's state now, whatever its slot holds
    /// ([`Recording::Always`]). See [`Self::record_step`].
    async fn persist_record(self: &Arc<Self>, workspace: &Arc<Workspace>) -> Result<(), String> {
        self.record_step(workspace, Recording::Always).await
    }

    /// Bring this session's pair in the store in line with its state, as
    /// `recording` says, under the record slot from the capture that decides
    /// the step through the settling of what the store answered. The only
    /// place a session's pair is written or removed.
    ///
    /// Unwritten text is rebased: its record is published under a new
    /// journal id, and the journal it replaces is removed only once that is
    /// `Done`. A state with nothing unwritten is invalidated: the record is
    /// removed, or, after a removal that was issued and not seen `Done`, the
    /// empty record ([`empty_record`]) is published and then removed, each a
    /// new attempt. A step that is not `Done` leaves the slot owing it, and
    /// the flusher's next tick tries again from its first operation; a
    /// journal's removal that fails is retried the same way and fails no
    /// caller. The error is the step's, where its record's publication or
    /// removal is not `Done`.
    ///
    /// A closed session writes and removes nothing: its close set `closed`
    /// under the slot after its own last record step, so a reconcile, a flush
    /// or a resolve that still holds it cannot remove or write over the pair
    /// of the session that took its path since.
    ///
    /// The slot's guard is the blocking job's while the I/O runs and comes
    /// back with the outcome: a caller dropped meanwhile (a cancelled
    /// request, a task aborted at a grace's end) lets no close and no reap
    /// past the slot before the I/O has returned, and leaves the slot
    /// `in_flight`, which the next step takes as unsettled.
    async fn record_step(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        recording: Recording,
    ) -> Result<(), String> {
        let held = SlotHeld::new(
            Arc::clone(&self.record_slot).lock_owned().await,
            Arc::clone(self),
        );
        self.step_and_clean(held, workspace, recording).await.1
    }

    /// [`Self::step_held`] under `held`, then the removal of a journal the
    /// slot owes: the record step as every caller but a push's repair runs
    /// it once it has the guard. Gives the guard back with the step's result,
    /// or none where a blocking job that owned it failed.
    async fn step_and_clean(
        self: &Arc<Self>,
        held: SlotHeld,
        workspace: &Arc<Workspace>,
        recording: Recording,
    ) -> (Option<SlotHeld>, Result<(), String>) {
        let (held, stepped) = self.step_held(held, workspace, recording).await;
        // `closed` is set under the slot: a closed session's path may be
        // another session's by now, and its journal is not this one's.
        let held = match held {
            Some(held) if held.slot.journal_owed() && !self.closed.load(Ordering::SeqCst) => {
                self.remove_owed_journal(held, workspace).await
            }
            held => held,
        };
        (held, stepped)
    }

    /// The record step under `held`, a guard on this session's slot its
    /// caller holds: all [`Self::record_step`] does once it has the guard,
    /// but the removal of an owed journal, which `record_step` runs after
    /// it. A push repairs an unsettled slot with it under the guard it
    /// already holds and leaves that removal owed: cleanup fails no caller,
    /// so it never runs inside a push's deadline, and the push's own
    /// creation of a journal replaces what is at the name, or the tick
    /// removes it. Gives the guard back with the step's result, or none where
    /// a blocking job that owned it failed; a caller dropped meanwhile leaves
    /// the guard with the job, as the record step does.
    async fn step_held(
        self: &Arc<Self>,
        mut held: SlotHeld,
        workspace: &Arc<Workspace>,
        recording: Recording,
    ) -> (Option<SlotHeld>, Result<(), String>) {
        if self.closed.load(Ordering::SeqCst) {
            return (Some(held), Ok(()));
        }
        held.slot.take_unsettled_step();
        let plan = self.record_plan(&held.slot, recording);
        #[cfg(test)]
        self.wait_at_record_gate().await;
        match plan {
            Some(plan) => self.run_plan(held, workspace, plan).await,
            None => (Some(held), Ok(())),
        }
    }

    /// Run `plan`'s I/O in a blocking job that owns `held`, and settle the
    /// slot from what the store answered. Gives the guard back with the
    /// step's result, or none where the job failed, its guard gone with it
    /// and `in_flight` still set.
    async fn run_plan(
        &self,
        mut held: SlotHeld,
        workspace: &Arc<Workspace>,
        plan: Plan,
    ) -> (Option<SlotHeld>, Result<(), String>) {
        let before = held.slot.issue(&plan);
        #[cfg(test)]
        let store_gate = self
            .store_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let (ws, path) = (Arc::clone(workspace), self.path.clone());
        let ran = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = &store_gate {
                gate.hold();
            }
            let ran = plan.run(&ws, &path);
            #[cfg(test)]
            if let Some(gate) = &store_gate {
                gate.landed();
            }
            (held, ran)
        })
        .await;
        let ran = match ran {
            Ok((back, ran)) => {
                held = back;
                ran
            }
            Err(error) => {
                return (
                    None,
                    Err(format!("document recovery write task failed: {error}")),
                )
            }
        };
        let stepped = held.slot.settle(ran, before);
        match &stepped {
            // The record's name holds the committed state's record, or
            // nothing, and any journal beside it is void: nothing of a
            // push's step this session refused is left to load.
            Ok(()) => recovery::unmark(workspace, &self.path),
            Err(error) => {
                tracing::debug!(
                    path = self.path,
                    %error,
                    first = held.slot.fault.as_deref(),
                    "a record step of a document is not done"
                );
            }
        }
        (Some(held), stepped)
    }

    /// Make `intent` durable in this session's pair under `held`, before its
    /// file is written: an `intent` frame appended to the slot's own journal,
    /// or a journal of the record's id created holding it, where the slot is
    /// settled, its pair current and the frame fits ([`frame_step`]); else,
    /// and where that creation is not `Done`, a rebase of the session's
    /// state that carries it in the record's `intent` field, which repairs an
    /// unsettled slot too. The write passes the record gate as every record
    /// step's does. A closed session
    /// writes nothing, and its intent is not `Done`. Gives the guard back
    /// with the step's result, or none where a blocking job that owned it
    /// failed.
    async fn write_intent(
        self: &Arc<Self>,
        mut held: SlotHeld,
        workspace: &Arc<Workspace>,
        intent: &journal::Intent,
    ) -> (Option<SlotHeld>, Result<(), String>) {
        if self.closed.load(Ordering::SeqCst) {
            return (Some(held), Err("the document session is closed".into()));
        }
        held.slot.take_unsettled_step();
        let (step, record) = {
            let mut st = self.lock_state();
            let step = journal::intent_frame(intent)
                .ok()
                .and_then(|frame| frame_step(&held.slot, &st, None, frame, true));
            let record = record_of(&self.path, &st).map(|record| {
                let mut record = record.with_journal(journal::new_id());
                record.intent = Some(intent.clone());
                Box::new(record)
            });
            if step.is_none() && record.is_some() {
                st.recovery_pending = false;
            }
            (step, record)
        };
        #[cfg(test)]
        self.wait_at_record_gate().await;
        match (step, record) {
            (Some(step), fallback) => {
                self.run_frame_step(held, workspace, step, fallback, Some(intent.clone()))
                    .await
            }
            (None, Some(record)) => self.run_plan(held, workspace, Plan::Rebase(record)).await,
            (None, None) => (
                Some(held),
                Err("the session holds no unwritten text to record an intent over".into()),
            ),
        }
    }

    /// Withdraw `withdrawn`, an open intent whose writer answered that
    /// nothing of it was published, under `held`: the slot forgets it, then a
    /// `cancel` frame is appended to the slot's own journal where the slot is
    /// settled, its pair current with the intent on record and the frame
    /// fits; else the record step of what is owed ([`Recording::Owed`]), an
    /// unsettled slot's repair or a rebase, whose record carries no intent.
    /// No `cancel` is appended to the journal of an unsettled slot, nor over
    /// a pair that is not current. A withdrawal that is not `Done` is logged
    /// and leaves the pair owed. Gives the guard back, unless a blocking job
    /// that owned it failed.
    async fn withdraw_intent(
        self: &Arc<Self>,
        mut held: SlotHeld,
        workspace: &Arc<Workspace>,
        withdrawn: &journal::Intent,
    ) -> Option<SlotHeld> {
        held.slot.intent = None;
        if self.closed.load(Ordering::SeqCst) {
            return Some(held);
        }
        let step = {
            let st = self.lock_state();
            journal::cancel_frame(withdrawn.version)
                .ok()
                .and_then(|frame| frame_step(&held.slot, &st, Some(withdrawn), frame, false))
        };
        let (held, withdrew) = match step {
            Some(step) => {
                #[cfg(test)]
                self.wait_at_record_gate().await;
                self.run_frame_step(held, workspace, step, None, None).await
            }
            None => self.step_and_clean(held, workspace, Recording::Owed).await,
        };
        if let Err(error) = withdrew {
            tracing::warn!(
                path = self.path,
                %error,
                "a flush's intent was not withdrawn from the store; its pair is owed a rebase"
            );
        }
        held
    }

    /// Run `step` in a blocking job that owns `held`, and take in what it
    /// answered as making the pair carry `carries` ([`RecordSlot::framed`]).
    /// A creation that is not `Done` is followed in the same job by the
    /// publication of `fallback`, where there is one, as a push's creation
    /// that fails is followed by its record step. The step is in flight from
    /// before its I/O until that is taken in. Gives the guard back with the
    /// step's result, or none where the job failed.
    async fn run_frame_step(
        &self,
        mut held: SlotHeld,
        workspace: &Arc<Workspace>,
        step: FrameStep,
        fallback: Option<Box<RecoveryRecord>>,
        carries: Option<journal::Intent>,
    ) -> (Option<SlotHeld>, Result<(), String>) {
        held.slot.in_flight = true;
        let (ws, path) = (Arc::clone(workspace), self.path.clone());
        let ran = tokio::task::spawn_blocking(move || {
            let ran = match step {
                FrameStep::Append(frame) => Framed::Appended {
                    outcome: match &mut held.slot.journal {
                        SlotJournal::Own { handle, .. } => handle.append(&frame),
                        _ => Outcome::NotDone(ChanError::Io(
                            "the slot holds no journal of its own".into(),
                        )),
                    },
                    len: frame.len(),
                },
                FrameStep::Create(first) => {
                    match (
                        recovery::create_document_journal(&ws, &path, &first),
                        fallback,
                    ) {
                        (failed @ (Outcome::NotDone(_) | Outcome::Unknown(_)), Some(record)) => {
                            let creation_unknown = matches!(failed, Outcome::Unknown(_));
                            if let Outcome::NotDone(error) | Outcome::Unknown(error) = failed {
                                tracing::debug!(
                                    path,
                                    %error,
                                    "a document's journal was not created; its record is written"
                                );
                            }
                            Framed::Rebased {
                                wrote: Wrote::of(&record),
                                outcome: recovery::store_reported(&ws, &record),
                                creation_unknown,
                            }
                        }
                        (outcome, _) => Framed::Created {
                            outcome,
                            len: first.len(),
                        },
                    }
                }
            };
            (held, ran)
        })
        .await;
        match ran {
            Ok((mut held, ran)) => {
                let landed = held.slot.framed(ran, carries);
                (Some(held), landed)
            }
            Err(error) => (
                None,
                Err(format!("document recovery write task failed: {error}")),
            ),
        }
    }

    /// What a record step of this session does, as `recording` says and the
    /// committed state reads now, with `slot` held. Clears
    /// `recovery_pending`, as a capture does.
    ///
    /// The tick asks whether the pair is current before it builds a record,
    /// which copies the text and the baseline under the state lock: a pair
    /// that is current owes nothing, and only unwritten text can be current.
    fn record_plan(&self, slot: &RecordSlot, recording: Recording) -> Option<Plan> {
        let mut st = self.lock_state();
        st.recovery_pending = false;
        if recording == Recording::Owed && slot.current(&st) {
            return None;
        }
        if let Some(record) = record_of(&self.path, &st) {
            let mut record = record.with_journal(journal::new_id());
            record.intent = slot.intent_due().cloned();
            return Some(Plan::Rebase(Box::new(record)));
        }
        if recording == Recording::Owed && matches!(slot.holds, Holds::Absent) {
            return None;
        }
        Some(if slot.removal_issued {
            Plan::Empty(Box::new(empty_record(&self.path)))
        } else {
            Plan::Remove
        })
    }

    /// Remove the file at the journal's name that `held`'s slot owes, in a
    /// blocking job that owns the guard, and give the guard back, unless the
    /// job failed. A removal that is not `Done` stays owed for the flusher's
    /// next tick and is logged; it fails no caller and leaves the slot's
    /// fault as it is, since it is cleanup, not a publication or a removal of
    /// the record. Only a slot with no journal of its own or foreign owes one
    /// ([`SlotJournal::None`]), so a journal the slot appends to is never
    /// removed here.
    async fn remove_owed_journal(
        &self,
        held: SlotHeld,
        workspace: &Arc<Workspace>,
    ) -> Option<SlotHeld> {
        let (ws, path) = (Arc::clone(workspace), self.path.clone());
        let removed = tokio::task::spawn_blocking(move || {
            let removed = recovery::remove_document_journal(&ws, &path);
            (held, removed)
        })
        .await;
        match removed {
            Ok((mut held, Outcome::Done(()))) => {
                held.slot.journal = SlotJournal::None { owed: false };
                Some(held)
            }
            Ok((held, Outcome::NotDone(error) | Outcome::Unknown(error))) => {
                tracing::warn!(
                    path = self.path,
                    %error,
                    "a document's void journal could not be removed; left for the next tick"
                );
                Some(held)
            }
            Err(error) => {
                tracing::warn!(path = self.path, %error, "a document's journal removal task failed");
                None
            }
        }
    }

    /// This session's record slot, awaited until `deadline` for a step that
    /// carries new text (a push's, a whole-text write's); none where it was
    /// not free by then. Taken with no state lock held.
    async fn slot_by(self: &Arc<Self>, deadline: Instant) -> Option<SlotHeld> {
        let slot = Arc::clone(&self.record_slot).lock_owned();
        let slot = tokio::time::timeout_at(deadline.into(), slot).await.ok()?;
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut held = SlotHeld::new(slot, Arc::clone(self));
        #[cfg(test)]
        {
            held.at_release = self.push_hooks.at_release(&self.path);
        }
        Some(held)
    }

    /// `held`, its slot repaired first where it is unsettled, with the record
    /// step under the guard it holds ([`Self::step_held`]), within
    /// `deadline`: a step that carries new text starts only over a settled
    /// slot. `Err` where the repair is not `Done` by then.
    async fn repaired_by(
        self: &Arc<Self>,
        held: SlotHeld,
        workspace: &Arc<Workspace>,
        deadline: Instant,
    ) -> Result<SlotHeld, NotRecorded> {
        if !held.slot.unsettled() {
            return Ok(held);
        }
        let repair = self.step_held(held, workspace, Recording::Owed);
        match tokio::time::timeout_at(deadline.into(), repair).await {
            Ok((Some(held), Ok(()))) if !held.slot.unsettled() => Ok(held),
            Ok((Some(held), _)) => Err(NotRecorded::new(
                "the pair's repair is not done",
                held.slot.fault.clone(),
            )),
            Ok((None, _)) => Err(NotRecorded::new("the pair's repair failed", None)),
            Err(_) => Err(NotRecorded::new(
                "the pair was not repaired by the deadline",
                None,
            )),
        }
    }

    /// Commit `updates`, whose step is `Done`, under the state lock `st` and
    /// the slot `held`: the text the batch makes where it changed it
    /// (`text`), each update's version and log entry, one that changes
    /// nothing included, the dirty mark and the updates fanned to every
    /// attachment; then the step settled with its mark disarmed, and the
    /// slot at the new head.
    fn commit_stepped(
        &self,
        st: &mut DocState,
        held: &mut SlotHeld,
        text: Option<changes::Applied>,
        updates: Vec<UpdateJson>,
    ) {
        let base = st.version;
        if let Some(applied) = text {
            st.text = applied.text;
            st.len16 = applied.len16;
        }
        let entries: Vec<Arc<LoggedUpdate>> = updates
            .into_iter()
            .map(|update| {
                let cost = changeset_cost(&update.changes) + update.client_id.len();
                Arc::new(LoggedUpdate {
                    client_id: update.client_id,
                    changes: update.changes,
                    cost,
                })
            })
            .collect();
        let frame = updates_frame(&self.epoch, base, entries.iter());
        for entry in entries {
            st.append_log(entry);
        }
        st.mark_dirty();
        st.fan(&frame);
        held.push_settled();
        held.slot.recorded_version = Some(st.version);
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

    /// Hold this session's next record write or removal at its gate.
    #[cfg(test)]
    pub(crate) fn test_hold_next_record(&self, gate: RecordGate) {
        *self
            .record_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Hold this session's next reload that resolves between its change of
    /// the session and its record step.
    #[cfg(test)]
    pub(crate) fn test_hold_after_resolve(&self, gate: RecordGate) {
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

    /// Hold the IO of this session's next record write or removal inside its
    /// blocking job.
    #[cfg(test)]
    pub(crate) fn test_hold_next_store(&self, gate: StoreGate) {
        *self
            .store_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Call `hook` in the job of each of this session's pushes, from now on,
    /// between two updates of the batch's fold.
    #[cfg(test)]
    pub(crate) fn test_between_push_updates(&self, hook: impl FnMut() + Send + 'static) {
        *self
            .push_hooks
            .between_updates
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(hook));
    }

    /// Hold this session's next push or whole-text write whose step is
    /// `Done` at its gate, once its job's result is back and before the state
    /// lock of its commit.
    #[cfg(test)]
    pub(crate) fn test_hold_next_push_commit(&self, gate: RecordGate) {
        *self
            .push_hooks
            .commit
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Call `hook` with this session's path where its next push or
    /// whole-text write lets go of the slot: once `SlotHeld`'s own drop has
    /// run and before the guard is released, whichever way it ends.
    #[cfg(test)]
    pub(crate) fn test_on_next_push_release(&self, hook: impl FnOnce(&str) + Send + 'static) {
        *self
            .push_hooks
            .released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(hook));
    }

    /// Hold the next off-lock job that owns this session's io lock (a disk
    /// fold's or a reload's diff) at a gate inside it, before its work.
    #[cfg(test)]
    pub(crate) fn test_hold_in_next_off_lock_job(&self, gate: StoreGate) {
        *self
            .off_lock_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Hold this session's next write of its file inside the blocking job
    /// that does it, once the file holds the text and before the session
    /// takes in what the write left; the flush says when it has the
    /// writer's answer, its job ended, and is about to take the slot to act
    /// on it.
    #[cfg(test)]
    pub(crate) fn test_hold_in_next_write(&self, gate: StoreGate) {
        *self
            .file_write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    /// Mark this session's record as not known to hold its state, as a
    /// record write or removal whose outcome is unknown leaves it: the slot
    /// unsettled and its step owed.
    #[cfg(test)]
    pub(crate) fn test_mark_record_pending(&self) {
        self.record_slot
            .try_lock()
            .expect("no record step holds the slot")
            .holds = Holds::Unsettled;
        self.lock_state().recovery_pending = true;
    }

    /// Hold this session's next write of its file at its gate, after the
    /// capture that decides it and before the write.
    #[cfg(test)]
    pub(crate) fn test_hold_next_write(&self, gate: RecordGate) {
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

    /// The flusher tick's record step: what the committed state owes at
    /// this try ([`Recording::Owed`]), under the record slot alone, so it
    /// never waits behind a slow disk write. Unwritten text owes a rebase
    /// where its pair is not current; nothing unwritten owes an
    /// invalidation where the slot is not absent.
    async fn persist_pending_recovery(self: &Arc<Self>, workspace: &Arc<Workspace>) {
        if !self.lock_state().recovery_pending {
            return;
        }
        if let Err(error) = self.record_step(workspace, Recording::Owed).await {
            tracing::warn!(
                path = self.path,
                %error,
                "document recovery persistence degraded"
            );
        }
    }

    #[cfg(test)]
    pub(crate) async fn persist_recovery(self: &Arc<Self>, workspace: &Arc<Workspace>) {
        let _io = self.io_lock.lock().await;
        if let Err(error) = self.persist_record(workspace).await {
            tracing::warn!(
                path = self.path,
                %error,
                "document recovery persistence degraded"
            );
        }
    }

    /// Start this session's record slot as `slot`: a load hands a session it
    /// builds what it knows of the pair before anyone else holds it. The
    /// state's mirror of an outstanding intent follows it, so the flusher's
    /// pass settles a session built over a slot that holds one.
    fn set_record_slot(&mut self, slot: RecordSlot) {
        self.state
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .intent_outstanding = slot.intent.is_some();
        self.record_slot = Arc::new(tokio::sync::Mutex::new(slot));
    }

    /// Take this session's io lock, for as long as the caller, or a blocking
    /// job it hands the guard to, keeps the guard.
    async fn lock_io(&self) -> IoGuard {
        Arc::clone(&self.io_lock).lock_owned().await
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, DocState> {
        // Session state remains memory-safe after a panicking writer; recover
        // so cleanup and later requests continue from the state it left.
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    // Test-surface accessor; production code reads the atomic directly.
    #[cfg(test)]
    pub fn attach_count(&self) -> usize {
        self.attach_count.load(Ordering::Relaxed)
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

    /// Current authority text plus the session CAS token, for the GET
    /// divert: a client about to attach sees exactly the bytes its
    /// snapshot will carry, under a token consistent with the session.
    #[cfg(test)]
    pub fn authority_view(&self) -> (String, Option<i64>) {
        let st = self.lock_state();
        (st.text.clone(), st.flushed_mtime_ns)
    }

    /// Atomic GET view: authority bytes and every piece of metadata
    /// the client must retain for a subsequent CAS write.
    pub(crate) fn http_read_view(&self) -> HttpReadView {
        let st = self.lock_state();
        HttpReadView {
            content: st.text.clone(),
            disk_mtime_ns: st.flushed_mtime_ns,
            authority_version: st.version,
            epoch: Some(self.epoch.clone()),
            disk_conflicted: st.session_state.conflict_disk_mtime_ns().is_some(),
            conflict_mtime_ns: st.session_state.conflict_disk_mtime_ns(),
            conflict_disk_side: st.session_state.conflict_disk_side(),
        }
    }

    /// Atomic PUT preflight view: authority, session token, and an
    /// outer conflict marker carrying the retained disk token.
    pub(crate) fn http_write_view(&self) -> HttpWriteView {
        let st = self.lock_state();
        HttpWriteView {
            disk_mtime_ns: st.flushed_mtime_ns,
            authority_version: st.version,
            epoch: Some(self.epoch.clone()),
            conflict_mtime_ns: st.session_state.conflict_disk_mtime_ns(),
            conflict_disk_side: st.session_state.conflict_disk_side(),
            write_budget: st.write_limit(),
        }
    }

    /// The id of this session object; see the field.
    pub(crate) fn epoch(&self) -> &str {
        &self.epoch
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

    /// Replace the whole authority text as a synthetic update from
    /// `client_id`, diffed under the state lock within its budget. Fans like
    /// any edit and marks the session dirty; the caller decides when to
    /// flush.
    #[cfg(test)]
    pub fn apply_replace(&self, client_id: &str, new_text: &str) -> Result<(), ApplyError> {
        let mut st = self.lock_state();
        if new_text.len() as u64 > st.write_budget {
            return Err(ApplyError::DocTooLarge {
                bytes: new_text.len() as u64,
                limit: st.write_budget,
            });
        }
        if new_text != st.text {
            let changes = synthetic_changes(&st.text, new_text, client_id, DiffBudget::UnderLock);
            self.replace_locked(&mut st, client_id, new_text.to_string(), changes);
            st.mark_dirty();
            // No record holds this text until the write that follows records
            // it: a close in between keeps the session rather than let it go.
            st.recovery_pending = true;
        }
        Ok(())
    }

    /// Apply an HTTP replacement only while automatic persistence is
    /// permitted. Collaborative updates remain live during conflicts;
    /// PUT must instead direct the caller to explicit resolution
    /// without mutating authority.
    ///
    /// A changed text is recorded before it is applied, as a push is
    /// ([`DocAttachHandle::push`]), its step a push's of one `$http` update,
    /// and settled by `deadline`, which the route counts from the moment it
    /// has read the whole body. In this order:
    ///
    /// 1. The judgment ([`Self::http_replace_refusal`]) under the state lock,
    ///    then the update diffed off every lock against the text it judged.
    /// 2. The record slot, awaited until the deadline; then the freeze and
    ///    the close again, before any I/O; then the repair of an unsettled
    ///    slot within the deadline.
    /// 3. Under the state lock, the whole judgment again, and the diff reused
    ///    where the version is still its own, or made again under the lock.
    ///    A write that names the version it read is stale once an update
    ///    landed while it diffed; one that names its base hash is judged by
    ///    the text alone, as at its first look.
    /// 4. The step, in a push's job with the slot's guard and the step's
    ///    mark armed: the next text admitted first, then a delta where the
    ///    pair is current and the batch's frame fits the journal, else the
    ///    record step.
    /// 5. `Done`: under the state lock, the whole judgment a third time, with
    ///    the write's own arrival and preconditions, the head the step was
    ///    built on, and the deadline not passed; with all of them the commit
    ///    and the fan in that same hold. Else nothing commits, the slot is
    ///    unsettled and the mark stays armed.
    ///
    /// The judgment a third time, since an attach answered with a snapshot
    /// stamps its fence with no slot, the session's file time moves without
    /// it, and the fence is the one check that refuses a write naming a base
    /// hash once the text is back at that base. Every judgment of 1 to 3
    /// answers its own outcome, and nothing of the write is in the store
    /// then; a slot not had by the deadline, a repair that is not done
    /// (failed or late), or a step that did not commit, answers
    /// [`HttpWriteError::Unrecorded`] and nothing else, whatever the third
    /// judgment found, since the store may hold the write.
    ///
    /// A write that names no file token, the session holding no file time,
    /// is held against what its route found at the path
    /// ([`WritePreconditions::at_path`]), whatever else it names (its version
    /// alone, a base hash, the session's own text): over a regular file the
    /// session has not met it is refused ([`HttpReplaceOutcome::FileAtPath`]),
    /// and with nothing looked for it misses its precondition. Only no file
    /// lets it apply, and its flush then creates the file.
    ///
    /// The attach fence: a changed write that reached the server before the
    /// last attach answered with a snapshot is refused as stale, whatever
    /// object, version or base hash it names. It was sent before a page
    /// judged that snapshot, which may hold the same edit as unsent text:
    /// applied, the page's push of it would land a second time. A version
    /// does not tell such a write apart, since a new object counts from
    /// zero and one object's text can return to an earlier state, and a
    /// matching base hash says only that the snapshot's text is what the
    /// write was based on, which is exactly the doubling case. The write
    /// either is in the snapshot or never lands; a save made after the
    /// attach, from a tab that left live editing, arrived after it and is
    /// judged as any other. An arrival in the same clock tick as the attach
    /// counts as before it: a refusal costs a retry, a doubled edit does
    /// not undo itself.
    ///
    /// While the registry's `editors` are frozen nothing is applied, and the
    /// write is refused as frozen whether or not a close took the session
    /// meanwhile: a removal, a reset, an import or a close is between its
    /// look at this text and its close, or past the close and in its
    /// teardown, and a write taken now, here or judged again on the disk
    /// path, could land over the text the close wrote. Read under the state
    /// lock, as a push reads it, so a write that passed this before a
    /// holder took its share is in the text that holder's capture sees.
    ///
    /// A session a close took after the route looked it up, with no freeze
    /// held (the reaper's close), takes nothing
    /// ([`HttpReplaceOutcome::Closed`]): the route judges the write again by
    /// what holds the path now. Read under the state lock, under which every
    /// close sets `closed`, so a write applied before is in the text the
    /// close saw.
    ///
    /// Nor does a session that turned removed after the route looked it up
    /// ([`HttpReplaceOutcome::Removed`]), read under the same lock as the
    /// reconcile that removes it: the write goes to the disk path, where the
    /// path's lock orders it with any other write that recreates the file,
    /// and a write applied here would give the session text the file lacks
    /// while that other write publishes the path, or answer 200 over no file.
    pub(crate) async fn apply_http_replace(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        client_id: &str,
        new_text: &str,
        preconditions: WritePreconditions,
        editors: &Freezes,
        deadline: Instant,
    ) -> Result<HttpReplaceOutcome, HttpWriteError> {
        // The body enters the authority as every other text does, its line
        // ends LF ([`normalize_lf`]): a CR would reach every page, and an
        // unchanged save that spells the lines with CRLF is the text itself.
        let normalized;
        let new_text = if new_text.contains('\r') {
            normalized = normalize_lf(new_text.to_owned());
            normalized.as_str()
        } else {
            new_text
        };
        let (version, authority) = {
            let st = self.lock_state();
            if let Some(refused) =
                self.http_replace_refusal(&st, new_text, &preconditions, editors)?
            {
                return Ok(refused);
            }
            if new_text == st.text {
                return Ok(HttpReplaceOutcome::Applied {
                    version: st.version,
                });
            }
            (st.version, st.text.clone())
        };
        let prepared = self
            .diff_off_lock(version, authority, new_text.to_owned(), client_id)
            .await;

        let Some(held) = self.slot_by(deadline).await else {
            return Err(self.unrecorded(NotRecorded::new(
                "the record slot was not free by the deadline",
                None,
            )));
        };
        // A freeze or a close that began while the write waited for the slot
        // refuses it before the repair writes anything.
        if editors.held() {
            return Ok(HttpReplaceOutcome::Frozen);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Ok(HttpReplaceOutcome::Closed);
        }
        let held = self
            .repaired_by(held, workspace, deadline)
            .await
            .map_err(|missed| self.unrecorded(missed))?;

        let job = {
            let st = self.lock_state();
            if let Some(refused) =
                self.http_replace_refusal(&st, new_text, &preconditions, editors)?
            {
                return Ok(refused);
            }
            if new_text == st.text {
                return Ok(HttpReplaceOutcome::Applied {
                    version: st.version,
                });
            }
            let changes = match prepared {
                Some(prepared) if prepared.version == st.version => prepared.changes,
                // When the blocking task failed (it panicked, or the runtime
                // is shutting down), or when the version moved and the write
                // still passed above: only a base hash admits a write over
                // another version, and only while the text is back at that
                // base, so this diffs the text the write replaces.
                _ => synthetic_changes(&st.text, new_text, client_id, DiffBudget::UnderLock),
            };
            PushJob {
                current: held.slot.current(&st),
                record: Box::new(pushed_record(
                    &self.path,
                    &st,
                    st.version.saturating_add(1),
                    held.slot.intent_due(),
                )),
                text: st.text.clone(),
                len16: st.len16,
                version: st.version,
                budget: st.write_limit(),
                updates: vec![UpdateJson {
                    client_id: client_id.to_owned(),
                    changes,
                }],
                held,
                workspace: Arc::clone(workspace),
                word: Arc::new(JobWord::new()),
                deadline,
            }
        };
        let version = job.version;
        let end = job.landed().await;
        #[cfg(test)]
        changes::add_walk_counts(self.push_hooks.take_walked());
        let Stepped {
            mut held,
            ran,
            before,
            text,
            updates,
        } = match end {
            Ok(JobEnd::Stepped(stepped)) => *stepped,
            Ok(JobEnd::Refused(_, PushError::Apply(error))) => {
                return Err(HttpWriteError::Apply(error));
            }
            Ok(JobEnd::Refused(held, _)) => {
                let fault = held.slot.fault.clone();
                return Err(self.unrecorded(NotRecorded::new(
                    "the step was not ready by the deadline",
                    fault,
                )));
            }
            Ok(JobEnd::Abandoned) => {
                return Err(self.unrecorded(NotRecorded::new("the step was abandoned", None)));
            }
            Err(missed) => return Err(self.unrecorded(missed)),
        };
        held.took_step(ran, before)
            .map_err(|missed| self.unrecorded(missed))?;

        #[cfg(test)]
        self.push_hooks.wait_at_commit().await;
        let mut st = self.lock_state();
        let judged = self.http_replace_refusal(&st, new_text, &preconditions, editors);
        if !matches!(judged, Ok(None)) || st.version != version || Instant::now() >= deadline {
            // The step is in the store and the write is not committed.
            held.slot.holds = Holds::Unsettled;
            drop(st);
            let fault = held.slot.fault.clone();
            return Err(self.unrecorded(NotRecorded::new(
                "the step landed once the write was judged otherwise or the deadline passed",
                fault,
            )));
        }
        self.commit_stepped(&mut st, &mut held, text, updates);
        let version = st.version;
        drop(st);
        drop(held);
        Ok(HttpReplaceOutcome::Applied { version })
    }

    /// Refuse a whole-text write as not recorded, logging why.
    fn unrecorded(&self, missed: NotRecorded) -> HttpWriteError {
        tracing::warn!(
            path = self.path,
            why = missed.why,
            fault = missed.fault.as_deref(),
            "a whole-text write was not recorded and is refused"
        );
        HttpWriteError::Unrecorded
    }

    /// The answer an HTTP replacement gets from the session as it stands
    /// without touching the authority: frozen editors, a close that took it,
    /// a removed file, a retained conflict, preconditions that do not hold,
    /// or a text past the write budget. None lets it apply.
    fn http_replace_refusal(
        &self,
        st: &DocState,
        new_text: &str,
        preconditions: &WritePreconditions,
        editors: &Freezes,
    ) -> Result<Option<HttpReplaceOutcome>, ApplyError> {
        if editors.held() {
            return Ok(Some(HttpReplaceOutcome::Frozen));
        }
        // A close took this session: it takes and writes nothing.
        if self.closed.load(Ordering::SeqCst) {
            return Ok(Some(HttpReplaceOutcome::Closed));
        }
        if matches!(st.session_state, SessionState::Removed) {
            return Ok(Some(HttpReplaceOutcome::Removed));
        }
        if let SessionState::Conflicted(conflict) = &st.session_state {
            return Ok(Some(HttpReplaceOutcome::Conflicted {
                disk_mtime_ns: conflict.disk_mtime_ns,
                disk_side: conflict.disk_side(),
            }));
        }
        let content_equal = new_text == st.text;
        let fenced = st
            .snapshot_fence
            .is_some_and(|at| preconditions.arrived.is_some_and(|arrived| arrived <= at));
        if fenced && !content_equal {
            return Ok(Some(HttpReplaceOutcome::Stale {
                current_version: st.version,
                disk_mtime_ns: st.flushed_mtime_ns,
            }));
        }
        // The authority text is LF already: its hash is the normalized one.
        let base_matches = preconditions
            .base_sha256
            .map(|base| chan_workspace::loaded_text_sha256(&st.text) == base);
        match check_write_preconditions_based(
            st.flushed_mtime_ns,
            Some(LiveAuthority {
                version: st.version,
                epoch: Some(&self.epoch),
            }),
            content_equal,
            base_matches,
            preconditions,
        ) {
            Ok(()) => {}
            Err(WritePreconditionError::Required) => {
                return Ok(Some(HttpReplaceOutcome::PreconditionRequired {
                    current_version: st.version,
                    disk_mtime_ns: st.flushed_mtime_ns,
                }));
            }
            Err(WritePreconditionError::Conflict) => {
                return Ok(Some(HttpReplaceOutcome::Stale {
                    current_version: st.version,
                    disk_mtime_ns: st.flushed_mtime_ns,
                }));
            }
        }
        // A session that holds no file time has not read whatever file is at
        // its path now, and a write that names no file token says nothing of
        // one, whatever else it names (a version, the base hash of this text,
        // this very text): such a write is held against what its route found
        // at the path under the path's lock.
        if st.flushed_mtime_ns.is_none() && !preconditions.names_a_file_token() {
            match preconditions.at_path {
                PathLook::NoFile => {}
                PathLook::File { mtime_ns } => {
                    return Ok(Some(HttpReplaceOutcome::FileAtPath {
                        current_version: st.version,
                        disk_mtime_ns: mtime_ns,
                    }));
                }
                PathLook::NotLooked => {
                    return Ok(Some(HttpReplaceOutcome::PreconditionRequired {
                        current_version: st.version,
                        disk_mtime_ns: None,
                    }));
                }
            }
        }
        if new_text.len() as u64 > st.write_limit() {
            return Err(ApplyError::DocTooLarge {
                bytes: new_text.len() as u64,
                limit: st.write_limit(),
            });
        }
        Ok(None)
    }

    /// Diff `new` against the authority text `authority` read at `version`
    /// on a blocking thread, so neither the state lock nor a runtime worker
    /// is held while it runs. None when the blocking task failed.
    async fn diff_off_lock(
        &self,
        version: u64,
        authority: String,
        new: String,
        client_id: &str,
    ) -> Option<Prepared> {
        let client_id = client_id.to_owned();
        let changes = tokio::task::spawn_blocking(move || {
            synthetic_changes(&authority, &new, &client_id, DiffBudget::OffLock)
        })
        .await
        .ok();
        #[cfg(test)]
        self.run_off_lock_probe();
        changes.map(|changes| Prepared { version, changes })
    }

    /// [`Self::diff_off_lock`] for a reload, whose caller holds `io_lock`:
    /// its job owns the guard `io` while it runs and answers it back.
    async fn diff_off_lock_held(
        &self,
        version: u64,
        authority: String,
        new: String,
        io: IoGuard,
    ) -> (Option<Prepared>, IoGuard) {
        let (changes, io) = self
            .off_lock_held(io, move || {
                synthetic_changes(&authority, &new, DISK_CLIENT, DiffBudget::OffLock)
            })
            .await;
        #[cfg(test)]
        self.run_off_lock_probe();
        (changes.map(|changes| Prepared { version, changes }), io)
    }

    /// Plan a disk fold on a blocking thread from the session as `key`,
    /// `authority` and `dirty_baseline` saw it, its job owning the caller's
    /// `io_lock` guard `io` while it runs and answering it back. None when
    /// the blocking task failed.
    async fn fold_off_lock(
        &self,
        key: FoldKey,
        authority: String,
        dirty_baseline: Option<String>,
        disk: String,
        io: IoGuard,
    ) -> (Option<PreparedFold>, IoGuard) {
        let (fold, io) = self
            .off_lock_held(io, move || {
                plan_disk_fold(
                    &authority,
                    &disk,
                    dirty_baseline.as_deref(),
                    DiffBudget::OffLock,
                    DiffBudget::OffLock,
                )
            })
            .await;
        #[cfg(test)]
        self.run_off_lock_probe();
        (fold.map(|fold| PreparedFold { key, fold }), io)
    }

    /// Run `job` on the blocking pool with this session's `io_lock` guard
    /// `io` owned by the job, as a flush's write job owns it, and answer the
    /// guard back: the lock is held for as long as the job runs, whether or
    /// not its caller is still there to wait for it. None when the job failed
    /// (it panicked, or a stopping runtime cancelled it before it ran); the
    /// guard went with it and is taken again.
    async fn off_lock_held<T: Send + 'static>(
        &self,
        io: IoGuard,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> (Option<T>, IoGuard) {
        #[cfg(test)]
        let gate = self
            .off_lock_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let ran = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = &gate {
                gate.hold();
            }
            let out = job();
            #[cfg(test)]
            if let Some(gate) = &gate {
                gate.landed();
            }
            (out, io)
        })
        .await;
        match ran {
            Ok((out, io)) => (Some(out), io),
            Err(_) => (None, self.lock_io().await),
        }
    }

    #[cfg(test)]
    fn run_off_lock_probe(&self) {
        let taken = self
            .off_lock_probe
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(mut probe) = taken {
            probe(self);
            *self
                .off_lock_probe
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(probe);
        }
    }

    /// Commit `new_text` as a synthetic update under an already-held
    /// state lock: log `changes`, which turn the authority into it, fan
    /// them, bump the version. Leaves dirty/token handling to the caller
    /// (the `$disk` and `$http` paths differ there).
    fn replace_locked(
        &self,
        st: &mut DocState,
        client_id: &str,
        new_text: String,
        changes: ChangeSetJson,
    ) {
        let cost = changeset_cost(&changes) + client_id.len();
        let entry = Arc::new(LoggedUpdate {
            client_id: client_id.to_string(),
            changes,
            cost,
        });
        let frame = updates_frame(&self.epoch, st.version, std::iter::once(&entry));
        st.len16 = changes::utf16_len(&new_text);
        st.text = new_text;
        st.append_log(entry);
        st.fan(&frame);
    }

    /// Apply a result supplied by the deterministic three-way merge
    /// gate, diffed under the state lock within its budget.
    #[cfg(test)]
    fn apply_merge_outcome(&self, disk_text: String, stat: &FileStat, outcome: MergeOutcome) {
        let disk_verbatim = !disk_text.contains('\r');
        let disk_text = normalize_lf(disk_text);
        let mut st = self.lock_state();
        let merged = match outcome {
            MergeOutcome::Merged(text) => Some(MergedText::new(
                &st.text,
                normalize_lf(text),
                DiffBudget::UnderLock,
            )),
            MergeOutcome::Conflict => None,
        };
        self.apply_merge_outcome_locked(&mut st, disk_text, stat, disk_verbatim, merged);
    }

    /// Take `merged` (None is the conflict) for the disk text `disk_text`.
    /// `disk_verbatim` is whether `disk_text` is still byte-for-byte what the
    /// file holds; the normalization that produced it happens at the read, so
    /// the answer has to be carried in rather than guessed from the argument.
    fn apply_merge_outcome_locked(
        &self,
        st: &mut DocState,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        merged: Option<MergedText>,
    ) {
        let disk_hash = content_hash(&disk_text);
        match merged {
            Some(MergedText { text, changes }) => {
                let dirty_since = st.session_state.dirty_since().unwrap_or_else(Instant::now);
                st.disk_echo.note_adopted(disk_hash);
                st.flushed_mtime_ns = stat.mtime_ns;
                st.flushed_size = stat.mtime_ns.map(|_| stat.size);
                if let Some(changes) = changes {
                    self.replace_locked(st, DISK_CLIENT, text, changes);
                }
                st.baseline = DurableBaseline {
                    content: disk_text,
                    content_hash: disk_hash,
                    mtime_ns: stat.mtime_ns,
                    authority_version: st.version,
                    verbatim: disk_verbatim,
                };
                st.write_budget = semantic_write_budget(Some(stat.size));
                let merged = if st.text == st.baseline.content {
                    SessionState::Clean
                } else {
                    SessionState::Dirty { since: dirty_since }
                };
                st.set_session_state(merged);
                st.flush_now = st.session_state.is_dirty();
                st.clear_flush_failures();
            }
            None => {
                DocSession::enter_conflict_locked(st, disk_hash, stat.mtime_ns);
            }
        }
    }

    fn enter_conflict_locked(st: &mut DocState, disk_version: u64, disk_mtime_ns: Option<i64>) {
        let baseline_version = st.baseline.content_hash;
        // The time of the disk side held where this enters the conflict the
        // session holds again, over the same side.
        let held_time = match &st.session_state {
            SessionState::Conflicted(conflict)
                if conflict.baseline_version == baseline_version
                    && conflict.disk_version == disk_version =>
            {
                Some(conflict.disk_mtime_ns)
            }
            _ => None,
        };
        let reentered = held_time.is_some();
        let id = match &st.session_state {
            SessionState::Conflicted(conflict) if reentered => conflict.id.clone(),
            _ => format!("doc-{}", NEXT_CONFLICT_ID.fetch_add(1, Ordering::Relaxed)),
        };
        let conflict = SessionConflict {
            id,
            baseline_version,
            disk_version,
            authority_version: st.version,
            disk_mtime_ns,
            pending: None,
        };
        // Announce entry, and every change of the retained side, its bytes
        // or its time, to every attachment: an overwrite names the side its
        // page was told. An identical re-entry has nothing new to say.
        let frame = (held_time != Some(disk_mtime_ns)).then(|| held_conflict_frame(&conflict));
        st.set_session_state(SessionState::Conflicted(conflict));
        st.flush_now = false;
        if let Some(frame) = frame {
            st.fan(&frame);
        }
    }

    /// Fold clean external disk content into the session. Dirty
    /// divergence runs a deterministic three-way merge from the
    /// durable baseline.
    ///
    /// The fold is planned off the state lock (the merge and the update's
    /// diff) and committed under it while the session still holds what it
    /// was planned from; otherwise it is planned again, and after
    /// `OFF_LOCK_ATTEMPTS` lost races it is planned under the lock: the merge
    /// within the budget off it, paid once, so edits that merge off the lock
    /// still merge, and the update's diff within the budget under it, past
    /// which the update is one span.
    ///
    /// It takes the caller's `io_lock` guard `io` and answers it back, so the
    /// lock is held throughout, every attempt included: each attempt's job
    /// owns the guard while it runs off the state lock.
    ///
    /// `disk_verbatim` says whether `disk_text` is byte-for-byte what the file
    /// holds. The reconciler normalizes at the read, so only the reader knows;
    /// a baseline stamped verbatim over LF-folded CRLF bytes makes the next CAS
    /// write compare an LF expectation against raw CRLF on disk, and that write
    /// is then refused on every tick forever.
    ///
    /// `corroborated` says whether the read has held unchanged for
    /// `CORROBORATE_AFTER`, as a dirty session's read has before it folds; a
    /// clean session's folds at once. A read that has not held merges into
    /// no dirty text: where the session has turned dirty, as it can while an
    /// attempt diffs, the read is recorded as an observation instead, and a
    /// later reconcile merges it once it has held.
    async fn merge_disk(
        &self,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        corroborated: bool,
        mut io: IoGuard,
    ) -> IoGuard {
        let disk_text = normalize_lf(disk_text);
        let mut prepared: Option<PreparedFold> = None;
        let mut attempts = 0;
        loop {
            let (key, authority, dirty_baseline) = {
                let mut st = self.lock_state();
                let key = FoldKey::of(&st);
                if key.dirty && !corroborated && disk_text != st.text {
                    let hash = content_hash(&disk_text);
                    if !matches!(
                        st.session_state.content_observation(),
                        Some((pending_hash, pending_mtime, _))
                            if pending_hash == hash && pending_mtime == stat.mtime_ns
                    ) {
                        st.session_state.observe_content(hash, stat.mtime_ns);
                    }
                    return io;
                }
                let dirty_baseline = key.dirty.then_some(st.baseline.content.as_str());
                let fold = match prepared.take() {
                    _ if disk_text == st.text => Some(DiskFold::Adopt(None)),
                    Some(prepared) if prepared.key == key => Some(prepared.fold),
                    _ if attempts == OFF_LOCK_ATTEMPTS => Some(plan_disk_fold(
                        &st.text,
                        &disk_text,
                        dirty_baseline,
                        DiffBudget::OffLock,
                        DiffBudget::UnderLock,
                    )),
                    _ => None,
                };
                if let Some(fold) = fold {
                    self.commit_disk_fold(&mut st, disk_text, stat, disk_verbatim, fold);
                    return io;
                }
                let dirty_baseline = dirty_baseline.map(str::to_owned);
                (key, st.text.clone(), dirty_baseline)
            };
            let (next, back) = self
                .fold_off_lock(key, authority, dirty_baseline, disk_text.clone(), io)
                .await;
            (prepared, io) = (next, back);
            attempts += 1;
        }
    }

    /// [`Self::merge_disk`] with this session's io lock taken first, as every
    /// caller holds it, and let go after.
    #[cfg(test)]
    async fn merge_disk_now(
        &self,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        corroborated: bool,
    ) {
        let io = self.lock_io().await;
        drop(
            self.merge_disk(disk_text, stat, disk_verbatim, corroborated, io)
                .await,
        );
    }

    fn commit_disk_fold(
        &self,
        st: &mut DocState,
        disk_text: String,
        stat: &FileStat,
        disk_verbatim: bool,
        fold: DiskFold,
    ) {
        let changes = match fold {
            DiskFold::Adopt(changes) => changes,
            DiskFold::Merged(merged) => {
                self.apply_merge_outcome_locked(st, disk_text, stat, disk_verbatim, Some(merged));
                return;
            }
            DiskFold::Conflict => {
                self.apply_merge_outcome_locked(st, disk_text, stat, disk_verbatim, None);
                return;
            }
        };
        // Adopted disk content joins the echo ring: a stale read
        // serving these bytes again is not a fresh external edit.
        let disk_hash = content_hash(&disk_text);
        st.disk_echo.note_adopted(disk_hash);
        if let Some(changes) = changes {
            self.replace_locked(st, DISK_CLIENT, disk_text.clone(), changes);
        }
        st.flushed_mtime_ns = stat.mtime_ns;
        st.flushed_size = stat.mtime_ns.map(|_| stat.size);
        st.baseline = DurableBaseline {
            content: disk_text,
            content_hash: disk_hash,
            mtime_ns: stat.mtime_ns,
            authority_version: st.version,
            verbatim: disk_verbatim,
        };
        st.write_budget = semantic_write_budget(Some(stat.size));
        st.set_session_state(SessionState::Clean);
        st.clear_flush_failures();
    }

    /// The file vanished from disk. Forget the token, stop the flush
    /// clock (a deliberate delete is never resurrected: the session takes
    /// no edit until a file is back at the path, which folds it back in),
    /// and tell every client.
    fn mark_removed(&self) {
        let mut st = self.lock_state();
        if st.session_state.is_dirty() {
            Self::enter_conflict_locked(&mut st, content_hash(REMOVED_DISK_MARKER), None);
            return;
        }
        Self::removed_locked(&mut st);
    }

    /// The removal of a session that holds no text its file lacks: what
    /// [`Self::mark_removed`] does to a clean session, and a move to each
    /// session whose file it took away.
    fn removed_locked(st: &mut DocState) {
        st.flushed_mtime_ns = None;
        st.flushed_size = None;
        st.write_budget = TEXT_WRITE_LIMIT;
        st.set_session_state(SessionState::Removed);
        st.flush_now = false;
        // Nothing to write is left, so no write is failing.
        st.clear_flush_failures();
        st.fan(&serialize(&ServerFrame::Removed));
    }

    /// Force the authority to adopt the CURRENT on-disk content: the
    /// explicit "reload from disk", valid in every session state. A
    /// retained conflict resolves in favor of the live disk (never the
    /// capture, which may lag further external writes), unflushed
    /// authority edits are discarded, and the baseline re-roots at the
    /// adopted read. A vanished file routes into the removed flow when
    /// a conflict retained a removal; any other unreadable disk leaves
    /// the session untouched and answers that the reload failed, for an
    /// honest error. While `editors` is frozen the session takes nothing, as
    /// it takes no push or classic write then.
    ///
    /// The reload takes the disk only while the session holds what the
    /// person chose over (`chosen`), judged under the state lock where the
    /// reload commits: an edit that reached the session after the choice
    /// (another window's push, or one a page sent after giving up on its
    /// request) makes it [`Resolution::Stale`], with nothing discarded.
    ///
    /// A reload that resolves records the state it leaves (a clean or a
    /// removed session's record removed) before it lets go of `io_lock`,
    /// which the reaper must take: a session the reload left clean is never
    /// reaped with the record of its conflict still in the store.
    pub(crate) async fn reload_from_disk(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        editors: &Freezes,
        chosen: &ChosenOver,
    ) -> Resolution {
        let io = self.lock_io().await;
        let (resolution, _io) = self.reload_locked(workspace, editors, chosen, io).await;
        if resolution == Resolution::Resolved {
            #[cfg(test)]
            self.wait_at_resolve_gate().await;
            if let Err(error) = self.persist_record(workspace).await {
                tracing::warn!(error = %error, path = %self.path, "persist document recovery failed");
            }
        }
        resolution
    }

    /// [`Self::reload_from_disk`] with the caller's `io_lock` guard `io`,
    /// answered back.
    async fn reload_locked(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        editors: &Freezes,
        chosen: &ChosenOver,
        mut io: IoGuard,
    ) -> (Resolution, IoGuard) {
        let ws = Arc::clone(workspace);
        let path = self.path.clone();
        let read = tokio::task::spawn_blocking(move || ws.read_text_with_stat(&path)).await;
        let Ok(read) = read else {
            return (Resolution::Failed, io);
        };
        let (disk_text, disk_stat) = match read {
            Ok(read) => read,
            Err(_) => {
                let ws = Arc::clone(workspace);
                let probe_path = self.path.clone();
                // `try_exists`, not `exists`: an unreachable mount must not
                // read as "absent" on a path that tears session state down.
                let exists =
                    tokio::task::spawn_blocking(move || ws.try_exists(&probe_path).unwrap_or(true))
                        .await
                        .unwrap_or(true);
                if exists {
                    // Present but unreadable (non-UTF-8, oversized):
                    // nothing safe to adopt.
                    return (Resolution::Failed, io);
                }
                let mut st = self.lock_state();
                if editors.held() {
                    return (Resolution::Frozen, io);
                }
                // A close took this session: it takes and writes nothing.
                if self.closed.load(Ordering::SeqCst) {
                    return (Resolution::Closed, io);
                }
                if chosen.passed_by(st.version, Some(self.epoch())) {
                    return (Resolution::Stale, io);
                }
                let was_conflicted = matches!(st.session_state, SessionState::Conflicted(_));
                st.flushed_mtime_ns = None;
                st.flushed_size = None;
                st.write_budget = TEXT_WRITE_LIMIT;
                st.set_session_state(SessionState::Removed);
                st.flush_now = false;
                st.clear_flush_failures();
                if was_conflicted {
                    let frame = ended_conflict_frame(None);
                    st.fan(&frame);
                }
                st.fan(&serialize(&ServerFrame::Removed));
                return (Resolution::Resolved, io);
            }
        };
        let disk_verbatim = !disk_text.contains('\r');
        let disk_text = normalize_lf(disk_text);
        // The update is diffed off the state lock and committed while the
        // authority is still the text it was diffed against; otherwise it is
        // diffed again, and after `OFF_LOCK_ATTEMPTS` lost races under the
        // lock within the budget the lock allows.
        let mut prepared: Option<Prepared> = None;
        let mut attempts = 0;
        loop {
            let (version, authority) = {
                let mut st = self.lock_state();
                if editors.held() {
                    return (Resolution::Frozen, io);
                }
                // A close took this session: it takes and writes nothing.
                if self.closed.load(Ordering::SeqCst) {
                    return (Resolution::Closed, io);
                }
                if chosen.passed_by(st.version, Some(self.epoch())) {
                    return (Resolution::Stale, io);
                }
                if disk_text == st.text {
                    self.commit_reload_locked(&mut st, disk_text, &disk_stat, disk_verbatim, None);
                    return (Resolution::Resolved, io);
                }
                let changes = match prepared.take() {
                    Some(prepared) if prepared.version == st.version => Some(prepared.changes),
                    _ if attempts == OFF_LOCK_ATTEMPTS => Some(synthetic_changes(
                        &st.text,
                        &disk_text,
                        DISK_CLIENT,
                        DiffBudget::UnderLock,
                    )),
                    _ => None,
                };
                if let Some(changes) = changes {
                    self.commit_reload_locked(
                        &mut st,
                        disk_text,
                        &disk_stat,
                        disk_verbatim,
                        Some(changes),
                    );
                    return (Resolution::Resolved, io);
                }
                (st.version, st.text.clone())
            };
            let (next, back) = self
                .diff_off_lock_held(version, authority, disk_text.clone(), io)
                .await;
            (prepared, io) = (next, back);
            attempts += 1;
        }
    }

    /// The rest of a reload, under the state lock: log `changes`, which turn
    /// the authority into the disk text (None when it already is that text),
    /// re-root the baseline at the disk text, leave the session clean and
    /// tell every attachment.
    fn commit_reload_locked(
        &self,
        st: &mut DocState,
        disk_text: String,
        disk_stat: &FileStat,
        disk_verbatim: bool,
        changes: Option<ChangeSetJson>,
    ) {
        let disk_hash = content_hash(&disk_text);
        let was_conflicted = matches!(st.session_state, SessionState::Conflicted(_));
        let changed = changes.is_some();
        if let Some(changes) = changes {
            self.replace_locked(st, DISK_CLIENT, disk_text.clone(), changes);
        }
        st.disk_echo.note_adopted(disk_hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        st.baseline = DurableBaseline {
            content: disk_text,
            content_hash: disk_hash,
            mtime_ns: disk_stat.mtime_ns,
            authority_version: st.version,
            verbatim: disk_verbatim,
        };
        st.write_budget = semantic_write_budget(Some(disk_stat.size));
        st.set_session_state(SessionState::Clean);
        st.flush_now = false;
        st.clear_flush_failures();
        if was_conflicted {
            let frame = ended_conflict_frame(disk_stat.mtime_ns);
            st.fan(&frame);
        }
        if changed {
            // The $disk update already carried the content; the flush
            // frame lands the clean state and the adopted CAS token.
            let frame = flush_frame(st);
            st.fan(&frame);
        } else {
            let frame = snapshot_frame(self, st);
            st.fan(&frame);
        }
    }

    /// Resolve a conflict in favor of the live authority. The
    /// retained disk token becomes the CAS expectation, the existing
    /// flush path writes safely, and a successful commit re-broadcasts
    /// the current authority.
    ///
    /// A write that fails resolves nothing, a write conflict with a file
    /// changed again since included: the session is conflicted again over
    /// the disk side it held, at the version its text is at, its pages are
    /// told so, and its record says so, unless the failed write met a newer
    /// conflict or the file's removal, which the session then holds instead.
    /// While `editors` is frozen, and once a close took the session, the
    /// session takes nothing, and so it does where it no longer holds what the
    /// person chose over (`chosen`, [`Resolution::Stale`]): a version it has
    /// passed, another object, or, where the request names the disk side it
    /// was shown, a file another program wrote, removed or created since.
    pub(crate) async fn overwrite_conflict(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
        editors: &Freezes,
        chosen: &ChosenOver,
    ) -> Resolution {
        let io = self.lock_io().await;
        // Under the io lock, which every reconcile takes, so the conflict
        // takes no other disk side between the look and the write.
        let found = look_at_disk(workspace, &self.path, document_disk_hash).await;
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
            if chosen.passed_by(st.version, Some(self.epoch()))
                || !chosen.finds(found.as_ref(), held)
            {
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
            let frame = ended_conflict_frame(conflict.disk_mtime_ns);
            st.fan(&frame);
            (conflict, kept.0, kept.1, kept.2)
        };
        let (written, _io) = flush_session_locked(self, workspace, self_writes, io).await;
        if !written {
            let mut st = self.lock_state();
            // Dirty still, or observing the disk the failed write met (a
            // write conflict reconciles first): the session holds this
            // conflict's text over the disk side it chose against.
            if matches!(
                st.session_state,
                SessionState::Dirty { .. }
                    | SessionState::Observing {
                        dirty_since: Some(_),
                        ..
                    }
            ) {
                let frame = held_conflict_frame(&conflict);
                st.flushed_mtime_ns = flushed_mtime_ns;
                st.flushed_size = flushed_size;
                st.baseline.verbatim = verbatim;
                // Pushes during the write moved the text on; the conflict
                // holds the text as it is now, as a push in a conflict moves
                // it, so its record names the version its text is at.
                let mut conflict = conflict;
                conflict.authority_version = st.version;
                st.set_session_state(SessionState::Conflicted(conflict));
                st.flush_now = false;
                st.fan(&frame);
            }
        }
        if let Err(error) = self.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %self.path, "persist document recovery failed");
        }
        if !written {
            return Resolution::Failed;
        }
        let st = self.lock_state();
        let frame = snapshot_frame(self, &st);
        st.fan(&frame);
        Resolution::Resolved
    }

    /// First half of a flush: capture the text and token under the
    /// lock. Returns None when there is nothing to flush. Clears
    /// `flush_now` either way.
    fn begin_flush(&self) -> Option<FlushJob> {
        let mut st = self.lock_state();
        st.flush_now = false;
        // An overwrite's bytes are its own flush's alone, written or not.
        let overwrite_over = st.overwrite_over.take();
        let overwrite = overwrite_over.is_some();
        st.session_state.dirty_since()?;
        st.flush_epoch_version = st.version;
        // The baseline names the bytes last committed to or adopted
        // from disk, and is what makes a matching mtime verifiable.
        // Only offer it while it is byte-for-byte the file and its
        // token still agrees with the session's: the reconcile echo
        // path adopts a fresh token without moving the baseline, and
        // claiming stale bytes are on disk would manufacture a
        // conflict out of nothing.
        let expected_disk = overwrite_over.or_else(|| {
            (st.baseline.verbatim && st.baseline.mtime_ns == st.flushed_mtime_ns)
                .then(|| st.baseline.content.clone())
        });
        Some(FlushJob {
            text: Arc::from(st.text.as_str()),
            expected_mtime_ns: st.flushed_mtime_ns,
            expected_disk,
            epoch: st.version,
            baseline: st.baseline.content.clone(),
            overwrite,
        })
    }

    /// Second half of a successful flush, under the record slot `slot` and
    /// the state lock: note the slot's intent published, adopt the fresh
    /// token, note the flushed content in the echo ring, clear dirty only if
    /// no edit landed while the write was in flight, and fan the flush
    /// state. It is the one change that commits before its record step where
    /// it leaves the session clean: its file is already published, so
    /// nothing waits on the settlement that follows it under the same hold.
    /// A push whose step is in flight holds the slot, so the baseline and
    /// the budget do not move before that push has settled.
    fn finish_flush(&self, slot: &mut RecordSlot, epoch: u64, stat: &FileStat, content: &str) {
        let mut st = self.lock_state();
        if let Some(held) = slot.intent.as_mut() {
            held.note = IntentNote::Published;
        }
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

    /// A flush did not reach the disk. Every attachment hears it now, from
    /// the first failure: a page that waits on its save, or that thinks its
    /// text written, learns at once that the file lacks it. The error is
    /// kept for attaches until a flush or an adopted disk state clears it.
    fn note_flush_failure(&self, message: String) {
        let mut st = self.lock_state();
        st.flush_failures += 1;
        st.fan(&flush_error_frame(&message));
        st.last_flush_error = Some(message);
    }

    /// Whether the session's text is not settled on disk: dirty, or held
    /// in a conflict.
    fn holds_unwritten_text(&self) -> bool {
        self.lock_state().session_state.is_dirty()
    }

    /// Whether the file this session held is gone and the session holds no
    /// text it lacks: the state in which it takes no edit, lets a classic
    /// write recreate the file and serves no read.
    pub(crate) fn is_removed(&self) -> bool {
        matches!(self.lock_state().session_state, SessionState::Removed)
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

/// What a conflicted session's flush says: it writes nothing until the
/// conflict is resolved.
const CONFLICT_FLUSH_ERROR: &str =
    "the file changed on disk and conflicts with this text; nothing is written until the conflict is resolved";

/// What `close_all` says of a session whose text it could not write.
const CLOSED_UNWRITTEN_ERROR: &str =
    "the document session closed before its text was written to the file";

/// What `close_all` says of a session it keeps open, its text in neither
/// its file nor its record.
const KEPT_UNWRITTEN_ERROR: &str =
    "the text is not written to the file and no recovery copy holds it; the session stays open";

/// What a socket says at the end of its shutdown grace of a session whose
/// close has not reached it and whose text its file does not hold: nothing
/// told the page whether the server kept that text. At the process's exit.
const UNCONFIRMED_AT_SHUTDOWN_ERROR: &str = "the server shut down before it could say whether \
     this text reached its file or a recovery copy: it may be lost on the server, and this page \
     may hold the only copy; copy it out to keep it";

/// [`UNCONFIRMED_AT_SHUTDOWN_ERROR`] at a close of the workspace (a
/// turn-off, a removal), where the server lives on.
const UNCONFIRMED_AT_CLOSE_ERROR: &str = "the workspace closed before the server could say \
     whether this text reached its file or a recovery copy: it may be lost on the server, and \
     this page may hold the only copy; copy it out to keep it";

/// What a shutdown's close says of a session whose text reached neither its
/// file nor its record, before `closed`: the server lets it go, and the page
/// holds the only copy.
const LOST_UNWRITTEN_ERROR: &str = "the workspace closed before this text reached its file or a \
     recovery copy: the text is lost on the server, and this page holds the only copy; copy it \
     out to keep it";

/// [`LOST_UNWRITTEN_ERROR`] at the process's exit (a restart, an upgrade, a
/// quit), where the workspace is not closed and the page dials again.
const LOST_AT_EXIT_ERROR: &str = "the server shut down before this text reached its file or a \
     recovery copy: the text is lost on the server, and this page holds the only copy; copy it \
     out to keep it";

struct FlushJob {
    /// The exact bytes the writer is handed: the head's text at `epoch`.
    text: Arc<str>,
    expected_mtime_ns: Option<i64>,
    /// The bytes the session believes are on disk, when it can vouch
    /// for them; the CAS verifies a matching mtime against these.
    expected_disk: Option<String>,
    epoch: u64,
    /// The baseline's text at the capture, what a plain flush's intent is
    /// captured over.
    baseline: String,
    /// Whether the flush is a conflict's overwrite, which writes over the
    /// bytes the overwrite's look found.
    overwrite: bool,
}

impl DocAttachHandle {
    /// The flush error a socket sends its page at the end of its shutdown
    /// grace when the session's close has not reached it: `None` while the
    /// file holds the session's text, else words that say the text may be
    /// lost on the server, since nothing told the page that it is kept, and
    /// that say what stopped: the server, at an exit, or the workspace, at a
    /// close.
    pub(crate) fn unconfirmed_at_shutdown(&self, stop: StopKind) -> Option<String> {
        let st = self.session.lock_state();
        st.session_state.is_dirty().then(|| {
            flush_error_frame(match stop {
                StopKind::Exit => UNCONFIRMED_AT_SHUTDOWN_ERROR,
                StopKind::Close => UNCONFIRMED_AT_CLOSE_ERROR,
            })
        })
    }

    #[cfg(test)]
    pub fn attach_id(&self) -> u64 {
        self.attach_id
    }

    #[cfg(test)]
    pub fn session(&self) -> &Arc<DocSession> {
        &self.session
    }

    /// The per-attachment frame stream, taken once by the socket pump.
    /// Every frame is a complete serialized `ServerFrame`.
    pub fn take_frames(&mut self) -> mpsc::UnboundedReceiver<String> {
        self.frames.take().expect("doc attach frames taken twice")
    }

    /// Version-gated batch push, recorded in the editor-session store before
    /// it is committed. A base-version mismatch is answered with
    /// `push-stale` on this attachment's own stream and returns Ok. A batch
    /// commits only once its step is `Done`: then its updates fan to every
    /// attachment (sender included) and `push-ok` follows to the sender,
    /// both queued under the state lock of the commit. An Err means the route
    /// should answer an `error` frame and drop this attachment; nothing of
    /// the batch is committed.
    ///
    /// `epoch` is the id of the session object the client read
    /// `base_version` from, when it names one. Another object's id is
    /// refused before the version is read: an equal number of two objects
    /// is a coincidence, not a base. So is every push into a session in the
    /// removed state ([`PushError::Removed`]), and every push while a move
    /// holds the session ([`PushError::Moving`]).
    ///
    /// The first argument is what `AppState::try_workspace` answered for
    /// this push: a cell held by a reset or an import refuses it as
    /// [`PushError::Resetting`], and no workspace as
    /// [`PushError::NotRecorded`], before any wait.
    ///
    /// The push is settled within [`PUSH_RECORD_DEADLINE`] of its call, every
    /// wait bounded by that one instant, in this order:
    ///
    /// 1. The reserved client ids, then, under the state lock alone, a
    ///    close, a freeze, another object, a move's mark and the removed
    ///    state, each refused by its own reason before any wait.
    /// 2. The record slot, awaited until the deadline; then the checks of 1
    ///    again under the slot.
    /// 3. An unsettled slot is repaired first ([`DocSession::step_held`]),
    ///    within the deadline; the push's own step starts only once that is
    ///    `Done`.
    /// 4. Under the state lock: the checks of 1 again, `push-stale`, a
    ///    `push-ok` with no step for no updates, and the read of the head.
    /// 5. A job on the blocking pool, with the slot's guard, advances the
    ///    head by the batch, admits the next text, chooses the step (a delta
    ///    in the journal or the record of the next head) and runs it,
    ///    each stage only while the push still waits for it.
    /// 6. The push waits for the job until the deadline, then abandons it.
    /// 7. A step that is `Done` commits under the state lock, once the checks
    ///    of 1 hold again, the head is the one the step was built on and the
    ///    deadline has not passed; else nothing commits, the slot is
    ///    unsettled, and the push is refused [`PushError::NotRecorded`].
    ///
    /// Once a step's I/O began, the only refusal is
    /// [`PushError::NotRecorded`]: the store may hold the push, and every
    /// other reason tells the page that nothing of it was applied.
    ///
    /// Ok carries the position of the answer (`push-ok` or `push-stale`) in
    /// this attachment's outbox: the number of frames queued to it from its
    /// registration up to and including that answer.
    pub async fn push(
        &self,
        workspace: Result<&Arc<Workspace>, StateAccessError>,
        base_version: u64,
        epoch: Option<&str>,
        updates: Vec<UpdateJson>,
    ) -> Result<u64, PushError> {
        let deadline = Instant::now() + self.registry.push_deadline();
        // The changes are already grammar-checked (UpdateJson carries a
        // typed ChangeSetJson from frame decode); only the reserved
        // synthetic-participant ids are ours to police.
        for update in &updates {
            if update.client_id.starts_with(RESERVED_CLIENT_PREFIX) {
                return Err(PushError::ReservedClientId(update.client_id.clone()));
            }
        }
        self.check(epoch)?;
        let workspace = match workspace {
            Ok(workspace) => Arc::clone(workspace),
            Err(StateAccessError::Busy) => return Err(PushError::Resetting),
            Err(StateAccessError::Missing | StateAccessError::Reopening) => {
                return Err(self.not_recorded("no workspace is open", None));
            }
        };

        let Some(held) = self.session.slot_by(deadline).await else {
            return Err(self.not_recorded("the record slot was not free by the deadline", None));
        };
        self.check(epoch)?;
        let held = match self.session.repaired_by(held, &workspace, deadline).await {
            Ok(held) => held,
            Err(missed) => return Err(self.not_recorded(&missed.why, missed.fault)),
        };

        let word = Arc::new(JobWord::new());
        let job = {
            let st = self.session.lock_state();
            if let Some(refused) = self.refusal(&st, epoch) {
                return Err(refused);
            }
            if st.version != base_version {
                let frame = serialize(&ServerFrame::PushStale {
                    version: st.version,
                    epoch: self.session.epoch.clone(),
                });
                st.send_to(self.attach_id, frame);
                return Ok(self.queued.load(Ordering::Relaxed));
            }
            if updates.is_empty() {
                let ok = serialize(&ServerFrame::PushOk {
                    version: st.version,
                    epoch: self.session.epoch.clone(),
                });
                st.send_to(self.attach_id, ok);
                return Ok(self.queued.load(Ordering::Relaxed));
            }
            let next = st.version.saturating_add(updates.len() as u64);
            PushJob {
                current: held.slot.current(&st),
                record: Box::new(pushed_record(
                    &self.session.path,
                    &st,
                    next,
                    held.slot.intent_due(),
                )),
                text: st.text.clone(),
                len16: st.len16,
                version: st.version,
                budget: st.write_limit(),
                updates,
                held,
                workspace,
                word,
                deadline,
            }
        };
        let version = job.version;
        let end = job.landed().await;
        #[cfg(test)]
        changes::add_walk_counts(self.session.push_hooks.take_walked());
        let stepped = match end {
            Ok(JobEnd::Stepped(stepped)) => *stepped,
            Ok(JobEnd::Refused(held, PushError::NotRecorded)) => {
                let fault = held.slot.fault.clone();
                return Err(self.not_recorded("the step was not ready by the deadline", fault));
            }
            Ok(JobEnd::Refused(_, refused)) => return Err(refused),
            Ok(JobEnd::Abandoned) => {
                return Err(self.not_recorded("the step was abandoned", None));
            }
            Err(missed) => return Err(self.not_recorded(&missed.why, missed.fault)),
        };
        let Stepped {
            mut held,
            ran,
            before,
            text,
            updates,
        } = stepped;
        if let Err(missed) = held.took_step(ran, before) {
            return Err(self.not_recorded(&missed.why, missed.fault));
        }

        #[cfg(test)]
        self.session.push_hooks.wait_at_commit().await;
        let mut st = self.session.lock_state();
        if self.refusal(&st, epoch).is_some() || st.version != version || Instant::now() >= deadline
        {
            // The step is in the store and the push is not committed.
            held.slot.holds = Holds::Unsettled;
            drop(st);
            let fault = held.slot.fault.clone();
            return Err(self.not_recorded(
                "the step landed once the session moved on or the deadline passed",
                fault,
            ));
        }
        self.session
            .commit_stepped(&mut st, &mut held, text, updates);
        let ok = serialize(&ServerFrame::PushOk {
            version: st.version,
            epoch: self.session.epoch.clone(),
        });
        st.send_to(self.attach_id, ok);
        let position = self.queued.load(Ordering::Relaxed);
        drop(st);
        drop(held);
        Ok(position)
    }

    /// Refuse this push by what the session's state holds now, read under
    /// the state lock ([`Self::refusal`]).
    fn check(&self, epoch: Option<&str>) -> Result<(), PushError> {
        let st = self.session.lock_state();
        self.refusal(&st, epoch).map_or(Ok(()), Err)
    }

    /// What refuses a push into the session as `st` holds it, in this order:
    /// a close, the registry's freeze, another session object, a move's mark
    /// and the removed state. Read under the state lock.
    fn refusal(&self, st: &DocState, epoch: Option<&str>) -> Option<PushError> {
        if self.session.closed.load(Ordering::Relaxed) {
            return Some(PushError::Closed);
        }
        if self.registry.freezes.held() {
            return Some(PushError::Resetting);
        }
        if epoch.is_some_and(|named| named != self.session.epoch) {
            return Some(PushError::WrongEpoch);
        }
        // A move holds the session: the page dials again, and its attach
        // waits for the move and meets the session it left.
        if st.move_mark.is_some() {
            return Some(PushError::Moving);
        }
        // A removed session takes no edit, whatever version the push names:
        // a stale answer would have the page rebase and send it again into
        // the same refusal.
        if matches!(st.session_state, SessionState::Removed) {
            return Some(PushError::Removed);
        }
        None
    }

    /// Refuse this push as not recorded, logging `why` with the first error
    /// the slot noted since its last publication or removal that was `Done`.
    fn not_recorded(&self, why: &str, fault: Option<String>) -> PushError {
        tracing::warn!(
            path = self.session.path,
            why,
            fault = fault.as_deref(),
            "a push was not recorded and is refused"
        );
        PushError::NotRecorded
    }

    /// Explicit catch-up: inside the log answers the missing updates,
    /// outside it answers a fresh snapshot; at the current version
    /// answers nothing. A version named with another object's id is
    /// outside this object's log whatever the number, as on a resume; one
    /// named with no id is read as this object's, the one the pulling
    /// socket is attached to, where a resume would answer a snapshot.
    pub fn pull(&self, version: u64, epoch: Option<&str>) {
        let st = self.session.lock_state();
        let same_object = epoch.is_none_or(|named| named == self.session.epoch);
        if same_object && version >= st.log_base && version <= st.version {
            if version < st.version {
                let frame = updates_frame(
                    &self.session.epoch,
                    version,
                    st.log.iter().skip((version - st.log_base) as usize),
                );
                st.send_to(self.attach_id, frame);
            }
        } else {
            let frame = snapshot_frame(&self.session, &st);
            st.send_to(self.attach_id, frame);
        }
    }

    /// Selection moved: clamp to the document, stamp the current
    /// version, store for future snapshots, and fan to the OTHER
    /// attachments (the owner knows its own selection).
    pub fn cursor(&self, anchor: u64, head: u64) {
        let mut st = self.session.lock_state();
        let Some(window_id) = st
            .attaches
            .get(&self.attach_id)
            .map(|s| s.window_id.clone())
        else {
            return;
        };
        let anchor = anchor.min(st.len16);
        let head = head.min(st.len16);
        let version = st.version;
        st.cursors.insert(
            self.attach_id,
            CursorPos {
                window_id: window_id.clone(),
                anchor,
                head,
                version,
            },
        );
        let frame = serialize(&ServerFrame::Cursor {
            id: self.attach_id,
            w: window_id,
            anchor,
            head,
            version,
        });
        st.fan_except(self.attach_id, &frame);
    }
}

impl Drop for DocAttachHandle {
    fn drop(&mut self) {
        let mut st = self.session.lock_state();
        st.attaches.remove(&self.attach_id);
        if st.cursors.remove(&self.attach_id).is_some() {
            let frame = serialize(&ServerFrame::CursorGone { id: self.attach_id });
            st.fan(&frame);
        }
        let last = st.attaches.is_empty();
        if last && !self.session.closed.load(Ordering::Relaxed) {
            self.session
                .detached_at
                .store(now_unix_millis(), Ordering::Relaxed);
            st.flush_now = true;
        }
        drop(st);
        self.session.attach_count.fetch_sub(1, Ordering::Relaxed);
        if last {
            self.registry.flush_wake.notify_one();
        }
    }
}

impl Default for DocRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// What a session for a path is built from on the disk.
struct Seed {
    disk: Option<(String, FileStat)>,
    /// The marker and token of a file present but unreadable as text, read
    /// only beside a record (without one, that file refuses the attach).
    unreadable_disk: Option<(u64, Option<i64>)>,
}

/// Read the disk for a session of `path`, beside a record of it or not:
/// the seeding read of an attach and of the open-time loader. Blocking.
fn seed_read(ws: &Workspace, path: &str, beside_record: bool) -> Result<Seed, ChanError> {
    // Beside a record, a path through a file where a directory was names a
    // gone file, as the loader judges it, so the record's text is held.
    let classified = if beside_record {
        recovery::classify_recorded_file(ws, path)?
    } else {
        ws.classify_workspace_path(path)?
    };
    let (disk, unreadable_disk) = match classified {
        WorkspacePath::Missing => (None, None),
        WorkspacePath::Regular(stat) | WorkspacePath::Directory(stat) => {
            match ws.read_text_with_stat(path) {
                Ok(read) => (Some(read), None),
                Err(error) if beside_record => (
                    None,
                    Some((unreadable_disk_hash(&stat, &error), stat.mtime_ns)),
                ),
                Err(error) => return Err(error),
            }
        }
        WorkspacePath::Special(kind) if beside_record => {
            let marker = format!("{UNREADABLE_DISK_MARKER}:special:{kind:?}");
            (None, Some((content_hash(&marker), None)))
        }
        WorkspacePath::Special(_) => {
            return Err(ChanError::Io(
                "document session source is not a regular file".into(),
            ));
        }
    };
    Ok(Seed {
        disk,
        unreadable_disk,
    })
}

/// Tells a test of each merge with an outside edit a load made for a path,
/// the merge the line "document recovery merged an outside edit" is logged
/// for. Keyed by the path alone, so each test names a path no other test
/// uses.
#[cfg(test)]
mod load_merges {
    use std::collections::HashMap;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{LazyLock, Mutex};

    static WATCHERS: LazyLock<Mutex<HashMap<String, Sender<()>>>> = LazyLock::new(Default::default);

    /// Be told of each merge a load makes for `path`.
    pub(super) fn watch(path: &str) -> Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(path.to_string(), tx);
        rx
    }

    pub(super) fn note(path: &str) {
        if let Some(tx) = WATCHERS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)
        {
            let _ = tx.send(());
        }
    }
}

/// How a load's settle of a pair against its file came out, which says what
/// the load still owes before the session is served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    /// The file holds the settled text: the pair holds nothing the file
    /// lacks.
    Clean,
    /// The pair holds the settled text, or, in a conflict, the pair holds
    /// one side and the file the other.
    Held,
    /// A merge with an outside edit, whose text neither the pair nor the
    /// file holds.
    Merged,
}

/// Who loads a path's pair, and so what the load does where the two
/// loaders differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loader {
    /// A page's first attach, which serves a session: the pair's, the
    /// file's where no pair holds text for one, or none, refused.
    Attach,
    /// The open of the workspace, which builds a session only from a pair
    /// that holds text its file lacks, and does with a pair whose file is
    /// gone what its `GoneFiles` says.
    Open(GoneFiles),
}

/// What the load of a path's pair came to.
enum Loaded {
    /// The load cannot go on, for this reason; what the store holds is left
    /// for a later load.
    Refused(AttachError),
    /// The open leaves the pair where it is, its text kept by no draft: its
    /// file is gone, or a session cannot be admitted holding its text, and
    /// this open keeps no draft ([`GoneFiles::Leave`]).
    Left,
    /// No pair holds text a session is built from: the path had none, or
    /// the load swept it, set it aside or kept its text as a draft. `slot`
    /// is what a session built from the file starts with: absent, or, where
    /// a settled record's removal was not `Done`, that record at class none
    /// (`NotDone`) or unsettled (`Unknown`).
    NoPair { slot: RecordSlot },
    /// The session the pair settled on, and how it settled.
    Built(Box<DocSession>, Settled),
}

/// Whether a session of `path` may be built holding `text` under
/// `write_budget`: the record of that text over itself fits, in a record's
/// worst shape ([`recovery::admits`]).
fn admitted(path: &str, write_budget: u64, text: &str) -> bool {
    let frame = RecoveryRecord::new(
        RecoveryKind::Document,
        path.to_string(),
        RecoveryAuthority {
            content: String::new(),
            version: 0,
            write_budget,
            flushed_mtime_ns: None,
        },
        RecoveryBaseline {
            content: String::new(),
            content_hash: 0,
            mtime_ns: None,
            authority_version: 0,
        },
        RecoveryState::Dirty,
    );
    recovery::admits(&frame, text)
}

/// `record` with its journal's replayed `head` as its authority: the head's
/// text, where a batch changed it, and its version, which a conflict's
/// version follows as a push into the conflict moves it.
fn replayed_over(mut record: RecoveryRecord, head: Option<journal::Replayed>) -> RecoveryRecord {
    let Some(head) = head else {
        return record;
    };
    if let changes::Effect::Changed(applied) = head.text {
        record.authority.content = applied.text;
    }
    record.authority.version = head.version;
    if let (RecoveryState::Conflicted { conflict }, Some(version)) =
        (&mut record.lifecycle, head.conflict_version)
    {
        conflict.authority_version = version;
    }
    record
}

/// Load `path`'s pair for `loader`: the one load both loaders' jobs run,
/// under the path's lock, which differ only in what they do with its
/// answer. A path marked in its store ([`recovery::marked`]) is loaded as
/// [`load_marked`] says, first of all the steps. Any other, in this order:
///
/// 1. Read the pair and set the store right for its class
///    ([`recovery::load`]); an I/O error refuses the load.
/// 2. Sweep a record that holds nothing unwritten (clean, removed, or an
///    older release's skipped marker), record then journal, once a journal
///    of its own id is preserved ([`recovery::load`]), and go on as with no
///    record; a session built from the file then starts with the slot the
///    sweep's outcome leaves ([`RecordSlot::removed_at_load`]).
/// 3. Admit the texts a session would hold: the replayed head and the
///    baseline. A pair either is not admitted for keeps its text as a draft
///    and builds nothing ([`keep_unadmitted`]).
/// 4. A file that is gone: the open keeps the text as a draft or leaves the
///    pair, as `GoneFiles` says; an attach, and an open whose draft is not
///    proven, settle in conflict with the removal. An open whose keep of the
///    draft answered an error starts its session's slot unsettled
///    ([`RecordSlot::draft_not_kept`]): the record may be gone.
/// 5. Settle the head against the file ([`DocSession::from_recovery`]).
/// 6. A merge whose text neither the pair nor the file holds has its record
///    published before the session is served ([`record_merge`]).
/// 7. A pair that settled clean is removed once its file is proven to hold
///    the settled text on stable storage ([`remove_settled_pair`]); where it
///    is not, the pair stays.
///
/// The drafts it keeps and the files it sets aside are told of in
/// `notices` before it returns. Blocking.
fn load_pair(
    workspace: &Workspace,
    path: &str,
    loader: Loader,
    notices: &Mutex<Vec<KeptNotice>>,
) -> Loaded {
    if recovery::marked(workspace, path) {
        return load_marked(workspace, path, loader, notices);
    }
    let loaded = match recovery::load(workspace, RecoveryKind::Document, path) {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::warn!(
                path,
                %error,
                "a document recovery record cannot be loaded; left for a later load"
            );
            return Loaded::Refused(error.into());
        }
    };
    tell(notices, set_aside_notices(&loaded.aside));
    // A journal of the record's id is at its name: the session's slot starts
    // over it as a foreign journal.
    let foreign = loaded.head.is_some();
    let record = match loaded.record {
        Some(record)
            if !matches!(
                record.lifecycle,
                RecoveryState::Clean | RecoveryState::Removed
            ) =>
        {
            record
        }
        None if !loaded.skipped => {
            return Loaded::NoPair {
                slot: RecordSlot::absent(),
            }
        }
        record => {
            let slot = match &record {
                Some(record) => RecordSlot::loaded(record, foreign),
                None => RecordSlot::marker(),
            };
            return Loaded::NoPair {
                slot: slot.removed_at_load(sweep_pair(workspace, path)),
            };
        }
    };
    let record = replayed_over(record, loaded.head);
    if !recovery::admits(&record, &record.authority.content)
        || !recovery::admits(&record, &record.baseline.content)
    {
        return keep_unadmitted(workspace, record, loader, notices);
    }
    // Only a file the workspace confirms missing, or whose path runs
    // through a file where a directory was, frees its path into a draft.
    // One that cannot be looked at keeps its record for a later load; a
    // directory or a special file at the path loads in conflict with it.
    let draft_not_kept = match recovery::classify_recorded_file(workspace, path) {
        Err(error) => {
            tracing::warn!(
                path,
                %error,
                "the file of a document recovery record cannot be checked; record kept"
            );
            return Loaded::Refused(error.into());
        }
        Ok(WorkspacePath::Missing) => match loader {
            Loader::Attach => false,
            Loader::Open(GoneFiles::Leave) => {
                tracing::info!(
                    path,
                    "the file of a document recovery record is gone; record left for an open \
                     that keeps it as a draft"
                );
                return Loaded::Left;
            }
            Loader::Open(GoneFiles::Draft) => {
                match recovery::keep_as_draft(workspace, &record, &record.authority.content) {
                    Ok(draft) => {
                        tell(notices, vec![KeptNotice::of(draft)]);
                        return Loaded::NoPair {
                            slot: RecordSlot::absent(),
                        };
                    }
                    // No draft to hold the text: the session holds it, in
                    // conflict with the missing file, as an attach builds it.
                    Err(error) => {
                        tracing::warn!(
                            path,
                            %error,
                            "keeping a recovered document as a draft failed; loading it in conflict"
                        );
                        true
                    }
                }
            }
        },
        Ok(_) => false,
    };
    let seed = match seed_read(workspace, path, true) {
        Ok(seed) => seed,
        Err(error) => {
            tracing::warn!(path, %error, "reading a recovered document failed; record kept");
            return Loaded::Refused(error.into());
        }
    };
    let slot = RecordSlot::loaded(&record, foreign);
    // A keep that answered an error may have removed the record.
    let slot = if draft_not_kept {
        slot.draft_not_kept()
    } else {
        slot
    };
    match DocSession::from_recovery(path, seed.disk, seed.unreadable_disk, record) {
        Ok((mut session, Settled::Merged)) => match record_merge(workspace, &mut session) {
            Ok(()) => Loaded::Built(Box::new(session), Settled::Merged),
            Err(error) => {
                tracing::warn!(
                    path,
                    %error,
                    "the record of a merge at load could not be written; not served"
                );
                Loaded::Refused(AttachError::Workspace(error))
            }
        },
        Ok((mut session, Settled::Clean)) => {
            let st = session
                .state
                .get_mut()
                .unwrap_or_else(|error| error.into_inner());
            let slot = match remove_settled_pair(workspace, path, &st.text) {
                Ok(removed) => slot.removed_at_load(removed),
                Err(error) => {
                    tracing::warn!(
                        path,
                        %error,
                        "a pair that settled clean stays: its file is not proven to hold its text"
                    );
                    slot
                }
            };
            session.set_record_slot(slot);
            Loaded::Built(Box::new(session), Settled::Clean)
        }
        Ok((mut session, settled)) => {
            session.set_record_slot(slot);
            Loaded::Built(Box::new(session), settled)
        }
        Err(error) => {
            tracing::warn!(path, %error, "a document recovery record does not load; kept");
            Loaded::Refused(AttachError::Task(error))
        }
    }
}

/// Publish the record of `session`, which a load settled on by merging an
/// outside edit into a text neither the pair nor the file holds, before the
/// session is served: the merged text over the file it read as its baseline,
/// at the merge's version, under a new journal id. Until then the text is
/// in neither, and a crash would lose a text a page may have been served.
/// The old journal, which the new record's id voids, is removed after. A
/// publication that is not `Done` is the error, and the session is not
/// served: after `NotDone` the store holds the old pair, after `Unknown` the
/// old pair or the new record whole, and a later load settles each on the
/// same merged text at the same version.
fn record_merge(workspace: &Workspace, session: &mut DocSession) -> Result<(), ChanError> {
    let record = session.record_capture();
    // The flusher's next tick takes what is owed, as for every loaded
    // session: the record written here is current, so the tick leaves it and
    // removes whatever is at the journal's name, which the slot owes.
    session
        .state
        .get_mut()
        .unwrap_or_else(|error| error.into_inner())
        .recovery_pending = true;
    let Some(record) = record else {
        return Err(ChanError::Io(
            "a merged session holds no unwritten text to record".into(),
        ));
    };
    recovery::store_reported(workspace, &record).into_result()?;
    session.set_record_slot(RecordSlot::loaded(&record, false));
    recovery::remove_void_journal(workspace, &session.path);
    Ok(())
}

/// Remove `path`'s pair, which a load settled clean on `text`, the text its
/// file holds, only once the file is proven to hold it on stable storage:
/// the pair is the only other copy of that text, and the bytes the load read
/// may be ones chan did not write and nobody has synced. A look at the file
/// ([`Workspace::look`]) must be present and its bytes, their line ends
/// normalised as a session normalises them, must be `text`; then that look
/// is synced as read ([`chan_workspace::LookedFile::sync_as_read`]: the file
/// through the handle it was read through, its folder and every directory up
/// to the workspace's root, then a check that the file was not written since
/// and that its name still holds it), which off Unix does nothing and proves
/// nothing; then the record goes, then the journal once the record's removal
/// is `Done`. A failure before the removal is the error, and the pair stays;
/// the answer is what the record's removal answered.
fn remove_settled_pair(
    workspace: &Workspace,
    path: &str,
    text: &str,
) -> Result<Outcome<()>, ChanError> {
    let file = match workspace.look(path) {
        Look::Present(file) => file,
        Look::Absent(error) | Look::NoLook(error) | Look::CannotBeRead { error, .. } => {
            return Err(error)
        }
    };
    let holds = match std::str::from_utf8(file.bytes()) {
        Ok(read) if read.contains('\r') => normalize_lf(read.to_string()) == text,
        Ok(read) => read == text,
        Err(_) => false,
    };
    if !holds {
        return Err(ChanError::Io(format!(
            "{path} does not hold the text its pair settled on"
        )));
    }
    file.sync_as_read()?;
    Ok(recovery::remove_pair(workspace, path))
}

/// Sweep `path`'s pair, whose record holds nothing a file lacks: the record,
/// then the journal, and answer what the record's removal answered. One that
/// is not `Done` is logged, and the record stays for the session's slot or a
/// later load.
fn sweep_pair(workspace: &Workspace, path: &str) -> Outcome<()> {
    let removed = recovery::remove_pair(workspace, path);
    if let Outcome::NotDone(error) | Outcome::Unknown(error) = &removed {
        tracing::warn!(path, %error, "sweeping a settled document recovery record failed");
    }
    removed
}

/// The load of a pair whose replayed text or baseline a session cannot be
/// admitted holding: no session is built from it, and its text is kept as
/// a draft, which removes the pair once the draft is proven. An open that
/// keeps no draft ([`GoneFiles::Leave`]) leaves the pair, and so does a
/// draft not proven, which refuses the load: a session an attach built from
/// the file could write over the pair.
fn keep_unadmitted(
    workspace: &Workspace,
    record: RecoveryRecord,
    loader: Loader,
    notices: &Mutex<Vec<KeptNotice>>,
) -> Loaded {
    let path = record.path.as_str();
    if loader == Loader::Open(GoneFiles::Leave) {
        tracing::warn!(
            path,
            "a recovered document's text is past what its record can hold; record left for an \
             open that keeps it as a draft"
        );
        return Loaded::Left;
    }
    tracing::warn!(
        path,
        "a recovered document's text is past what its record can hold; kept as a draft"
    );
    match recovery::keep_as_draft(workspace, &record, &record.authority.content) {
        Ok(draft) => {
            tell(notices, vec![KeptNotice::of(draft)]);
            Loaded::NoPair {
                slot: RecordSlot::absent(),
            }
        }
        Err(error) => {
            tracing::warn!(
                path,
                %error,
                "keeping a recovered document as a draft failed; record kept"
            );
            Loaded::Refused(error.into())
        }
    }
}

/// The load of `path` where it is marked in its store ([`recovery::marked`]):
/// its pair may hold a push's step that was refused once its I/O began, and
/// the session that refused it is gone, so no session is built from the
/// pair. The pair is read and set right for its class as every load does
/// ([`recovery::load`]); then a pair that holds unwritten text is replayed
/// and its text kept as a draft ([`recovery::keep_as_draft`]: the draft
/// proven, then the record's removal `Done`, then the journal's) and the
/// draft told of, and a record that holds nothing unwritten (clean, removed,
/// the empty record, an older release's marker) is swept with no draft.
/// Only then is the mark cleared, and a session is built from the file as
/// where no pair holds text. A load that cannot go on, and a draft not kept,
/// refuse the load and leave the mark for the next.
///
/// An open that keeps no draft ([`GoneFiles::Leave`]: an Everything reset's,
/// which wipes the drafts) does not load the path: its pair and its mark
/// stay, and the reset's look at the store names the path where its pair
/// holds unwritten text ([`recovery::unsettled`]).
fn load_marked(
    workspace: &Workspace,
    path: &str,
    loader: Loader,
    notices: &Mutex<Vec<KeptNotice>>,
) -> Loaded {
    if loader == Loader::Open(GoneFiles::Leave) {
        tracing::info!(
            path,
            "a document's pair may hold a push it refused; left for an open that keeps it as a \
             draft"
        );
        return Loaded::Left;
    }
    let loaded = match recovery::load(workspace, RecoveryKind::Document, path) {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::warn!(
                path,
                %error,
                "a document's pair that may hold a push it refused cannot be loaded; left for a \
                 later load"
            );
            return Loaded::Refused(error.into());
        }
    };
    tell(notices, set_aside_notices(&loaded.aside));
    let foreign = loaded.head.is_some();
    let slot = match loaded.record {
        Some(record)
            if !matches!(
                record.lifecycle,
                RecoveryState::Clean | RecoveryState::Removed
            ) =>
        {
            let record = replayed_over(record, loaded.head);
            match recovery::keep_as_draft(workspace, &record, &record.authority.content) {
                Ok(draft) => {
                    tell(notices, vec![KeptNotice::of(draft)]);
                    RecordSlot::absent()
                }
                Err(error) => {
                    tracing::warn!(
                        path,
                        %error,
                        "keeping a document's pair that may hold a push it refused as a draft \
                         failed; left for a later load"
                    );
                    return Loaded::Refused(error.into());
                }
            }
        }
        None if !loaded.skipped => RecordSlot::absent(),
        record => {
            let slot = match &record {
                Some(record) => RecordSlot::loaded(record, foreign),
                None => RecordSlot::marker(),
            };
            slot.removed_at_load(sweep_pair(workspace, path))
        }
    };
    recovery::unmark(workspace, path);
    Loaded::NoPair { slot }
}

/// The session an attach builds from `path`'s file, `seed`, where no pair
/// holds text for one, admitted as any text a session holds: a session
/// whose record could never be written would hold acknowledged text no
/// restart can recover. Its record slot starts as `slot`, the load's: a
/// slot that is not absent (a settled record whose removal was not `Done`)
/// leaves the session's record step owed, which removes that record.
fn build_from_file(path: &str, seed: Seed, slot: RecordSlot) -> Result<DocSession, AttachError> {
    let Some((text, stat)) = seed.disk else {
        return Err(AttachError::Workspace(ChanError::NotFound(format!(
            "not found: {path}"
        ))));
    };
    let mut session = DocSession::new(path, normalize_lf(text), &stat);
    if !session.record_fits() {
        return Err(AttachError::RecordTooLarge);
    }
    let owed = !matches!(slot.holds, Holds::Absent);
    session.set_record_slot(slot);
    session
        .state
        .get_mut()
        .unwrap_or_else(|error| error.into_inner())
        .recovery_pending = owed;
    Ok(session)
}

/// The load of an attach's job ([`load_pair`]): the session the pair
/// settled on, or the file's where no pair holds text for one. Blocking.
fn attach_load(
    ws: &Workspace,
    path: &str,
    notices: &Mutex<Vec<KeptNotice>>,
) -> Result<DocSession, AttachError> {
    match load_pair(ws, path, Loader::Attach, notices) {
        Loaded::Refused(error) => Err(error),
        Loaded::Left => Err(AttachError::Task(
            "the document's recovery record is left for a later load".into(),
        )),
        Loaded::NoPair { slot } => build_from_file(path, seed_read(ws, path, false)?, slot),
        Loaded::Built(session, _) => Ok(*session),
    }
}

/// The notices of the files a load set aside.
fn set_aside_notices(aside: &[recovery::UnusableRecord]) -> Vec<KeptNotice> {
    aside
        .iter()
        .map(|aside| KeptNotice::of(aside.notice()))
        .collect()
}

/// Add `fresh` to a registry's `notices`, as [`keep_notices`] keeps them: a
/// load's job tells of what it did before it returns.
fn tell(notices: &Mutex<Vec<KeptNotice>>, fresh: Vec<KeptNotice>) {
    if fresh.is_empty() {
        return;
    }
    keep_notices(
        &mut notices.lock().unwrap_or_else(|error| error.into_inner()),
        fresh,
    );
}

/// Leave `changes` to the document at `path` of `workspace` confirmed and
/// recorded but not written, as a process that ended before its flush leaves
/// them, and return where the record is: a record no session of the caller
/// holds.
#[cfg(test)]
pub(crate) async fn leave_dirty_record_in(
    workspace: &Arc<Workspace>,
    path: &str,
    changes: serde_json::Value,
) -> std::path::PathBuf {
    let before = Arc::new(DocRegistry::new());
    let mut page = before
        .attach(workspace, path, "w-before", None)
        .await
        .unwrap();
    let _frames = page.take_frames();
    page.push(
        Ok(workspace),
        0,
        None,
        vec![UpdateJson {
            client_id: "c1".into(),
            changes: serde_json::from_value(changes).unwrap(),
        }],
    )
    .await
    .unwrap();
    before.flush_pass(workspace, &SelfWrites::new()).await;
    let record = workspace
        .paths()
        .editor_sessions
        .join(format!("v1/documents/{path}.json"));
    assert!(record.is_file(), "the record was left");
    record
}

/// Remove a record the open-time loader found settled; a failure is logged
/// and the record is swept at a later open.
pub(crate) fn sweep_record(workspace: &Workspace, kind: RecoveryKind, path: &str) {
    if let Err(error) = recovery::remove(workspace, kind, path) {
        tracing::warn!(path, ?kind, %error, "sweeping a settled recovery record failed");
    }
}

impl DocRegistry {
    pub fn new() -> Self {
        Self::with_path_locks(Arc::default())
    }

    /// A registry that builds its sessions under the tenant's `path_locks`,
    /// shared with the drawing registry and the files route.
    pub(crate) fn with_path_locks(path_locks: Arc<PathLocks>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            flush_wake: Notify::new(),
            next_attach_id: AtomicU64::new(1),
            freezes: Arc::default(),
            path_locks,
            notices: Arc::default(),
            #[cfg(test)]
            build_gate: Mutex::new(None),
            #[cfg(test)]
            read_gate: Mutex::new(None),
            #[cfg(test)]
            push_deadline: Mutex::new(PUSH_RECORD_DEADLINE),
        }
    }

    /// How long a push may take to be settled ([`PUSH_RECORD_DEADLINE`]).
    fn push_deadline(&self) -> Duration {
        #[cfg(test)]
        return *self
            .push_deadline
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        #[cfg(not(test))]
        PUSH_RECORD_DEADLINE
    }

    /// The deadline of a whole-text write whose body the route had read whole
    /// at `read`: a push's length from then, as a push's clock starts once
    /// its whole frame is read ([`DocSession::apply_http_replace`]).
    pub(crate) fn write_deadline(&self, read: Instant) -> Instant {
        read + self.push_deadline()
    }

    /// Settle every push from now on within `deadline` in place of
    /// [`PUSH_RECORD_DEADLINE`].
    #[cfg(test)]
    pub(crate) fn test_set_push_deadline(&self, deadline: Duration) {
        *self
            .push_deadline
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = deadline;
    }

    /// Hold the next first attach once it holds its path's lock, before its
    /// disk read.
    #[cfg(test)]
    pub(crate) fn test_hold_next_read(&self, gate: RecordGate) {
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

    /// Hold the next first attach between its disk read and its insert.
    #[cfg(test)]
    pub(crate) fn test_hold_next_build(&self, gate: RecordGate) {
        *self
            .build_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(gate);
    }

    #[cfg(test)]
    async fn wait_at_build_gate(&self) {
        let gate = self
            .build_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.await;
        }
    }

    /// The per-path locks this registry builds sessions under.
    pub(crate) fn path_locks(&self) -> &Arc<PathLocks> {
        &self.path_locks
    }

    /// Refuse every push, and every classic write a session would take,
    /// until the returned share of the freeze drops; other holders' shares
    /// are untouched by its end. A push and a classic write read the freeze
    /// under their session's state lock, so once this returns, a capture
    /// that takes that lock has seen every change that will land.
    pub(crate) fn freeze(&self) -> FreezeHold {
        self.freezes.hold()
    }

    /// The registry's freeze, for a classic write to read under its
    /// session's state lock ([`DocSession::apply_http_replace`]).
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
        crate::collab_sessions::notices_still_there(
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

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<DocSession>>> {
        // A poisoned registry still contains memory-safe session entries;
        // recover so cleanup and later requests continue from that state.
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The live session for a path, if any (the GET/PUT diverts and
    /// the reconciler key on this).
    pub fn get(&self, path: &str) -> Option<Arc<DocSession>> {
        self.lock_sessions()
            .get(path)
            .filter(|s| !s.closed.load(Ordering::Relaxed))
            .cloned()
    }

    fn sessions_snapshot(&self) -> Vec<Arc<DocSession>> {
        self.lock_sessions().values().cloned().collect()
    }

    /// Attach to the session for `path`, creating it from disk on the
    /// first attachment. The returned handle's frame stream already
    /// carries the catch-up: a full `snapshot`, or, for a usable
    /// `resume`, the incremental `updates` plus current
    /// cursors and flush state. Enqueued under the same lock that
    /// registers the attachment, so no update can slip in between.
    pub async fn attach(
        self: &Arc<Self>,
        workspace: &Arc<Workspace>,
        path: &str,
        window_id: &str,
        resume: Option<Resume<'_>>,
    ) -> Result<DocAttachHandle, AttachError> {
        // The registry and the path locks key on one spelling of a path, the
        // one every route and the loader use.
        let path =
            &chan_workspace::fs_ops::rel_path_text(&chan_workspace::fs_ops::validate_rel(path)?);
        loop {
            // Fast path: live session. A removed one is attached to only
            // under the path's lock, once the disk has been looked at.
            {
                let sessions = self.lock_sessions();
                if let Some(session) = sessions.get(path).filter(|session| !session.is_removed()) {
                    if let Some(handle) = self.register_attach(session.clone(), window_id, resume) {
                        return Ok(handle);
                    }
                    // Closed but not yet removed: fall through and
                    // seed a replacement.
                }
            }

            // First attach: the path's lock from before the disk read
            // through the insert, so a classic write on the disk path
            // either lands before this read or meets this session at its
            // last check. The read itself runs outside every other lock (it
            // enforces the editable-text gate, valid UTF-8, and the size
            // cap).
            let held = self.path_locks.lock(path).await;
            let removed = self
                .lock_sessions()
                .get(path)
                .filter(|session| session.is_removed())
                .cloned();
            if let Some(session) = removed {
                // A file back at a removed session's path (Save here, another
                // program) that the watcher has not told the session of yet:
                // it folds in now, as the reconciler folds it, so the page
                // gets the file and never the text the session let go, nor
                // `removed`. The classic write that put it there holds this
                // lock through its rename, so it is on disk by now.
                if file_is_back(workspace, path).await {
                    reconcile_session(&session, workspace).await;
                }
            }
            {
                let sessions = self.lock_sessions();
                if let Some(session) = sessions.get(path) {
                    if let Some(handle) = self.register_attach(session.clone(), window_id, resume) {
                        return Ok(handle);
                    }
                }
            }
            #[cfg(test)]
            self.wait_at_read_gate().await;
            let ws = Arc::clone(workspace);
            let read_path = path.to_string();
            let notices = Arc::clone(&self.notices);
            // The session is built where the disk was read, on the pool: a
            // record's merge with the disk and the record's size check are
            // bounded, not cheap, and a worker of the runtime serves sockets.
            // The job owns the path's lock until its last write and hands it
            // back with the session: a caller dropped meanwhile (a detach
            // ends the `select!` an attach is awaited in) lets no other load
            // of the path past the lock while the job can still write.
            let (_path, built) = tokio::task::spawn_blocking(move || {
                let built = attach_load(&ws, &read_path, &notices);
                (held, built)
            })
            .await
            .map_err(|e| AttachError::Task(e.to_string()))?;
            let session = built?;
            #[cfg(test)]
            self.wait_at_build_gate().await;

            let mut sessions = self.lock_sessions();
            match sessions.get(path) {
                Some(existing) if !existing.closed.load(Ordering::Relaxed) => {
                    let session = existing.clone();
                    if let Some(handle) = self.register_attach(session, window_id, resume) {
                        return Ok(handle);
                    }
                    // Raced a close between the lookups; start over.
                }
                _ => {
                    let session = Arc::new(session);
                    sessions.insert(path.to_string(), session.clone());
                    let handle = self
                        .register_attach(session, window_id, resume)
                        .expect("fresh session cannot be closed under the map lock");
                    return Ok(handle);
                }
            }
        }
    }

    /// The load every open makes ([`Self::load_recoveries_with`] and
    /// [`GoneFiles::Draft`]).
    #[cfg(test)]
    pub(crate) async fn load_recoveries(&self, workspace: &Arc<Workspace>) {
        self.load_recoveries_with(workspace, GoneFiles::Draft).await;
    }

    /// Load every document record a previous process left, before the
    /// workspace serves a request: at startup and at every reinstall of the
    /// workspace cell, keeping the text of a record whose file is gone as a
    /// draft ([`GoneFiles::Draft`]), and at an Everything reset, leaving such
    /// a record where it is ([`GoneFiles::Leave`]).
    ///
    /// A path that already has a session is skipped: that session owns the
    /// record. Each other record is handled under its path's lock. A clean or
    /// removed record, and an older release's skipped marker, is removed. A
    /// dirty or conflicted one becomes a detached session (`detached_at`
    /// stamped, so the reaper and the flusher treat it as any other), built
    /// as `from_recovery` settles it, and the flusher's next tick writes or
    /// removes its record for that state; a merge's record is written
    /// before the session is inserted ([`record_merge`]). One that settles
    /// clean is not kept, and its pair is removed once its file is proven
    /// synced ([`remove_settled_pair`]). A pair whose text a session cannot
    /// be admitted holding is kept as a draft ([`keep_unadmitted`]). A dirty
    /// or conflicted record whose file is confirmed gone
    /// becomes a draft and is removed, so the text is kept where the person
    /// sees it and a new file at the path starts clean (a path that runs
    /// through a file where a directory was is a file that is gone too), or
    /// with [`GoneFiles::Leave`] stays where it is; a directory or a special
    /// file at the path is not a gone file, and the record loads in conflict
    /// with it. A record the reader cannot use, by what it holds, is set
    /// aside ([`recovery::set_aside`]). One the read fails on for an I/O
    /// error, one whose file cannot be looked at (a mount that does not
    /// answer, a directory the process may not search), and one in a
    /// directory of the store that cannot be listed, is left for a later
    /// open. Recoveries that became a conflict or a draft, and every
    /// record set aside, are added to [`Self::recovery_notices`].
    ///
    /// Each path's lock is awaited without a thread, and only then is that
    /// record's filesystem work (its read, its file's, a draft, a removal) a
    /// job of the blocking pool: an attach that holds the path while its own
    /// read waits for a thread of the pool gets one, and the load goes on
    /// once the attach let the path go, finding its session. The job owns the
    /// path's lock until its last write and tells of the drafts it kept and
    /// the files it set aside before it returns, so an open whose task is
    /// aborted meanwhile lets no other load of the path past the lock while
    /// the job can still write, and leaves no draft untold. A conflict is told
    /// of once its session is in the map.
    pub(crate) async fn load_recoveries_with(&self, workspace: &Arc<Workspace>, gone: GoneFiles) {
        let listed = Arc::clone(workspace);
        let paths = match tokio::task::spawn_blocking(move || {
            recovery::list(&listed, RecoveryKind::Document)
        })
        .await
        {
            Ok(Ok(paths)) => paths,
            Ok(Err(error)) => {
                tracing::warn!(%error, "listing document recovery records failed");
                Vec::new()
            }
            Err(error) => {
                tracing::warn!(%error, "listing document recovery records failed");
                Vec::new()
            }
        };
        for path in paths {
            if self.get(&path).is_some() {
                continue;
            }
            let held = self.path_locks.lock(&path).await;
            if self.get(&path).is_some() {
                continue;
            }
            let (loading, at) = (Arc::clone(workspace), path.clone());
            let notices = Arc::clone(&self.notices);
            let (_path, session) = match tokio::task::spawn_blocking(move || {
                let session = load_recovery(&loading, &at, gone, &notices);
                (held, session)
            })
            .await
            {
                Ok(loaded) => loaded,
                Err(error) => {
                    tracing::warn!(path, %error, "loading a document recovery record failed");
                    continue;
                }
            };
            let Some(session) = session else {
                continue;
            };
            // Told once its session is in the map: the notice of a conflict
            // no session holds ends at the next read of the notices.
            let conflict = session.conflict_baseline();
            self.lock_sessions().insert(path.clone(), Arc::new(session));
            if let Some(baseline) = conflict {
                self.keep_notices(vec![KeptNotice {
                    notice: RecoveryNotice::Conflict { path },
                    conflict_baseline: Some(baseline),
                }]);
            }
        }
        let looked_at = Arc::clone(workspace);
        if let Ok(unusable) = tokio::task::spawn_blocking(move || {
            recovery::unusable(&looked_at, RecoveryKind::Document)
        })
        .await
        {
            self.keep_notices(set_aside_notices(&unusable));
        }
    }

    fn keep_notices(&self, notices: Vec<KeptNotice>) {
        tell(&self.notices, notices);
    }

    /// Register an attachment on `session` and enqueue its catch-up.
    /// None when the session is closed (caller retries against the
    /// map). Callers hold the registry map lock, which is what makes
    /// the closed check race-free against the reaper and `close_all`.
    ///
    /// A resume is answered incrementally only inside the log and only when
    /// it names this object: a version named with another object's id, or
    /// with none, gets the snapshot. A version read from another object can
    /// sit inside this one's log and name text this object never held, as a
    /// page of the previous release, which names no object, holds one from
    /// before a restart; that page takes a snapshot as it takes any. An
    /// incremental answer opens with an `updates` frame even when it has
    /// nothing to catch up on, so the client reads the object's id before
    /// it sends anything.
    fn register_attach(
        self: &Arc<Self>,
        session: Arc<DocSession>,
        window_id: &str,
        resume: Option<Resume<'_>>,
    ) -> Option<DocAttachHandle> {
        let attach_id = self.next_attach_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        let outbox = Outbox::new(tx);
        let queued = Arc::clone(&outbox.queued);
        let mut st = session.lock_state();
        if session.closed.load(Ordering::Relaxed) {
            return None;
        }
        let incremental = resume.filter(|resume| {
            resume.epoch == Some(session.epoch.as_str())
                && resume.version >= st.log_base
                && resume.version <= st.version
        });
        match incremental {
            Some(Resume { version: v, .. }) => {
                let frame = updates_frame(
                    &session.epoch,
                    v,
                    st.log.iter().skip((v - st.log_base) as usize),
                );
                outbox.send(frame);
                for (id, c) in &st.cursors {
                    outbox.send(serialize(&ServerFrame::Cursor {
                        id: *id,
                        w: c.window_id.clone(),
                        anchor: c.anchor,
                        head: c.head,
                        version: c.version,
                    }));
                }
                // Conflict transitions bump no version and fan only to
                // the attachments of that moment, so the incremental
                // path must restate the current conflict state or a
                // reconnect across a transition re-arms the silent
                // black hole (missed entry) or wedges the banner on
                // (missed exit).
                outbox.send(match &st.session_state {
                    SessionState::Conflicted(conflict) => held_conflict_frame(conflict),
                    _ => ended_conflict_frame(None),
                });
                outbox.send(flush_frame(&st));
            }
            None => {
                outbox.send(snapshot_frame(&session, &st));
                st.snapshot_fence = Some(Instant::now());
            }
        }
        // A failed write and a removal are states, not events: a page that
        // attaches or resumes after the frame that announced one hears it
        // again here, after its catch-up.
        if let Some(error) = &st.last_flush_error {
            outbox.send(flush_error_frame(error));
        }
        if matches!(st.session_state, SessionState::Removed) {
            outbox.send(serialize(&ServerFrame::Removed));
        }
        st.attaches.insert(
            attach_id,
            AttachSink {
                outbox,
                window_id: window_id.to_string(),
            },
        );
        drop(st);
        session.attach_count.fetch_add(1, Ordering::Relaxed);
        session.detached_at.store(0, Ordering::Relaxed);
        Some(DocAttachHandle {
            registry: Arc::clone(self),
            session,
            attach_id,
            frames: Some(rx),
            queued,
        })
    }

    /// One flusher sweep: flush every session that is due (debounce
    /// elapsed or flush requested). A session whose slot holds an intent is
    /// settled first, on every sweep and whatever its lifecycle; while the
    /// intent stands the sweep takes no capture of it and runs only its
    /// record step of what is owed.
    pub async fn flush_pass(&self, workspace: &Arc<Workspace>, self_writes: &SelfWrites) {
        for session in self.sessions_snapshot() {
            let (due, intent, recovery_pending) = {
                let st = session.lock_state();
                (
                    st.flush_now
                        || st
                            .session_state
                            .dirty_since()
                            .is_some_and(|since| since.elapsed() >= DOC_FLUSH_DEBOUNCE),
                    st.intent_outstanding,
                    st.recovery_pending,
                )
            };
            if intent
                && settle_session(&session, workspace, self_writes).await == Settle::Outstanding
            {
                session.persist_pending_recovery(workspace).await;
                continue;
            }
            if due {
                flush_session(&session, workspace, self_writes).await;
            } else if recovery_pending {
                session.persist_pending_recovery(workspace).await;
            }
        }
    }

    /// Drop sessions that have been fully detached past the grace
    /// window and hold nothing unflushed. Marks them closed under the
    /// map lock so a concurrent attach either finds them gone or sees
    /// the closed flag and reseeds.
    ///
    /// A session whose `io_lock` or record slot is held (a flush, a
    /// reconcile or a record step in flight) is left for a later pass:
    /// `closed` is set with both held, so no record step of the session
    /// lands after its close. So is one whose record does not yet say its
    /// state (`recovery_pending`: a change of state whose own record step has
    /// not run, its caller dropped before it included, or a removal that
    /// failed), and one whose slot is not absent and settled with nothing
    /// owed ([`RecordSlot::reapable`]): a closed session writes no record,
    /// and the one it would leave would bring back text the person chose
    /// against.
    pub fn reap_pass(&self) {
        let now = now_unix_millis();
        let mut sessions = self.lock_sessions();
        sessions.retain(|_, session| {
            let st = session.lock_state();
            let detached_at = session.detached_at.load(Ordering::Relaxed);
            let reap = st.attaches.is_empty()
                && !st.session_state.is_dirty()
                && !st.recovery_pending
                && detached_at > 0
                && now.saturating_sub(detached_at) >= DOC_DETACH_GRACE.as_millis() as i64;
            if !reap {
                return true;
            }
            let (Ok(_io), Ok(slot)) = (session.io_lock.try_lock(), session.record_slot.try_lock())
            else {
                return true;
            };
            if !slot.reapable() {
                return true;
            }
            session.closed.store(true, Ordering::SeqCst);
            false
        });
    }

    /// Registry-initiated close of a tenant that lives on (a storage reset,
    /// an import): write every session's record, then flush what can be
    /// flushed, tell every attachment `closed`, and drop the sessions. Pass
    /// the pre-swap workspace on reset so dirty sessions land on disk first.
    ///
    /// The registry is frozen for the whole close, so no push and no
    /// classic write lands between the close's look at a session's text and
    /// its end, whoever else holds or lets go of the freeze meanwhile.
    ///
    /// The records come first, every session's before any file is written,
    /// so a write to the workspace that stalls or fails keeps no session's
    /// text from its record. A session whose text did not reach the file
    /// tells its attachments so before `closed`, with the flush's error or,
    /// when there was no workspace to flush to, with a sentence of its own,
    /// and its record stays for the next open. A session whose text reached
    /// neither its file nor its record (both writes failed, or no workspace
    /// to write a record to) is kept open in the registry, with its
    /// attachments, and told so: a close never lets go of text it could not
    /// keep. The answer names both.
    pub async fn close_all(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
    ) -> ClosedSessions {
        self.close_sessions(reason, workspace, self_writes, CloseEnd::Keep)
            .await
    }

    /// The close of a tenant that is shutting down, for good or to be torn
    /// down (a process exit, a turn-off, a removal): as [`close_all`], but a
    /// session whose text reached neither its file nor its record cannot be
    /// kept, since nothing of the tenant outlives this. Every attachment of
    /// such a session is told that its text is lost on the server, so the
    /// page knows it holds the only copy; the answer names it as lost. A
    /// turn-off and a removal refuse before this while any text is in
    /// neither, unless the removal discards it.
    ///
    /// `stop` says what the shutdown is to the pages. At a close for good
    /// ([`StopKind::Close`]) every attachment then hears `closed`, which ends
    /// its page's live editing. At the process's exit ([`StopKind::Exit`]) it
    /// does not: the outbox ends after the last frame, and the page dials
    /// again once the server is back.
    ///
    /// Its caller writes the record of every session of both kinds first,
    /// with both registries frozen ([`RecordsFirst`] at a drain, the route's
    /// own step at a refill beside a stop), so this writes no record before
    /// it writes a file.
    ///
    /// [`RecordsFirst`]: crate::collab_sessions::RecordsFirst
    ///
    /// [`close_all`]: Self::close_all
    pub async fn close_all_at_shutdown(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        stop: StopKind,
    ) -> ClosedSessions {
        let end = match stop {
            StopKind::Close => CloseEnd::ForGood,
            StopKind::Exit => CloseEnd::Exit,
        };
        self.close_sessions("shutdown", workspace, self_writes, end)
            .await
    }

    /// The body of both closes; `end` says whether a session whose text
    /// reached neither its file nor its record is kept open or let go with
    /// its loss told, whether the close writes every record first or its
    /// caller did, as a shutdown's does, and whether the pages hear `closed`.
    async fn close_sessions(
        &self,
        reason: &'static str,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
        end: CloseEnd,
    ) -> ClosedSessions {
        let keep = end == CloseEnd::Keep;
        let _frozen = self.freeze();
        let sessions = self.sessions_snapshot();
        // A shutdown's caller wrote every session's record of both kinds
        // before it.
        if keep {
            if let Some(ws) = workspace {
                record_each(&sessions, ws).await;
            }
        }
        let mut closed = ClosedSessions::default();
        for session in sessions {
            let failures_before = session.lock_state().flush_failures;
            let _io =
                flush_and_record(&session, workspace, self_writes, session.lock_io().await).await;
            // `closed` is set under the record slot, after the close's last
            // record step: a record step of the session that was waiting for
            // the slot finds it closed and writes nothing.
            let slot = session.record_slot.lock().await;
            let mut st = session.lock_state();
            let unwritten = st.session_state.is_dirty();
            let unrecorded = slot.unrecorded(&st);
            if unrecorded && !keep {
                st.fan(&flush_error_frame(if end == CloseEnd::Exit {
                    LOST_AT_EXIT_ERROR
                } else {
                    LOST_UNWRITTEN_ERROR
                }));
                closed.lost.push(session.path.clone());
            } else if unwritten && st.flush_failures == failures_before {
                // A flush that failed has said why; one that stopped short of
                // the disk without a failure, or never ran, says it here.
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
            if end != CloseEnd::Exit {
                st.fan(&serialize(&ServerFrame::Closed { reason }));
            }
            st.attaches.clear();
            st.cursors.clear();
            drop(st);
            let mut map = self.lock_sessions();
            if map
                .get(&session.path)
                .is_some_and(|live| Arc::ptr_eq(live, &session))
            {
                map.remove(&session.path);
            }
        }
        closed.unwritten.sort();
        closed.kept.sort();
        closed.lost.sort();
        closed
    }

    /// Write or remove every session's record for its state now, before any
    /// file is written: the first step of a removal's or a turn-off's hold,
    /// taken for documents and drawings both before either kind is flushed,
    /// so a write to the workspace that stalls keeps no session of either
    /// kind from its record.
    pub(crate) async fn record_all(&self, workspace: &Arc<Workspace>) {
        record_each(&self.sessions_snapshot(), workspace).await;
    }

    /// Flush every session and write or remove its record for the state the
    /// flush leaves, closing none, and return the paths whose text reached
    /// neither its file nor its record. What a removal or a turn-off asks
    /// before it closes anything, once [`record_all`](Self::record_all) has
    /// run for both kinds, with every push and classic write refused and the
    /// workspace's cell held, so the answer stands until the close: text the
    /// close would let go refuses it while every session is still open. A
    /// session is judged as the close judges it, under its record slot
    /// ([`RecordSlot::unrecorded`]): it holds unwritten text that no pair in
    /// the store is known to replay to. With no workspace, that is what the
    /// last record step left.
    pub(crate) async fn flush_and_record_all(
        &self,
        workspace: Option<&Arc<Workspace>>,
        self_writes: &SelfWrites,
    ) -> Vec<String> {
        let mut unrecorded = Vec::new();
        for session in self.sessions_snapshot() {
            let _io =
                flush_and_record(&session, workspace, self_writes, session.lock_io().await).await;
            let slot = session.record_slot.lock().await;
            if slot.unrecorded(&session.lock_state()) {
                unrecorded.push(session.path.clone());
            }
        }
        unrecorded.sort();
        unrecorded
    }

    /// Flush every session now, closing none: what a reset that wipes the
    /// records asks first. Returns the paths whose text is still not on
    /// disk (a failed write, or a conflict), which such a reset refuses on.
    pub async fn flush_all(
        &self,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> Vec<String> {
        let mut unwritten = Vec::new();
        for session in self.sessions_snapshot() {
            session.lock_state().flush_now = true;
            flush_session(&session, workspace, self_writes).await;
            if session.holds_unwritten_text() {
                unwritten.push(session.path.clone());
            }
        }
        unwritten.sort();
        unwritten
    }

    /// The paths of the live sessions at `at` or under it as a folder: those
    /// a move of `at` takes.
    pub(crate) fn paths_at_or_under(&self, at: &str) -> Vec<String> {
        self.lock_sessions()
            .iter()
            .filter(|(path, session)| {
                !session.closed.load(Ordering::Relaxed)
                    && crate::collab_sessions::at_or_under(path, at)
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Flush the live session at `path` now, closing none, as
    /// [`flush_all`](Self::flush_all) flushes each, and say whether its text
    /// is still not on disk: a write that failed, or text taken after it. A
    /// session in a conflict holds text its file lacks and writes nothing, so
    /// it is not asked to write, which would tell its pages of a failed write
    /// nobody asked them for.
    pub(crate) async fn flush_path(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> bool {
        let Some(session) = self.get(path) else {
            return false;
        };
        if session.conflict_baseline().is_some() {
            return true;
        }
        session.lock_state().flush_now = true;
        flush_session(&session, workspace, self_writes).await;
        session.holds_unwritten_text()
    }

    /// Write the live session at `path` for a move of its file, under the
    /// session's io lock, until it holds no text its file lacks, and mark it
    /// removed in the same look at its state. A push takes no lock the move
    /// holds, so one read after the mark is refused `moving` and stays
    /// unsent in its page, which dials again and meets the session once the
    /// move settles it, and one read before it is in the file the move
    /// takes. The answer's [`Leaving`] keeps the io lock, so no reconcile
    /// reads the disk into the session until the move settles it. A session
    /// in a conflict is not asked to write, as [`Self::flush_path`] says.
    pub(crate) async fn write_for_move(
        &self,
        path: &str,
        workspace: &Arc<Workspace>,
        self_writes: &SelfWrites,
    ) -> MoveWrite {
        let Some(session) = self.get(path) else {
            return MoveWrite::Nothing;
        };
        if session.conflict_baseline().is_some() {
            return MoveWrite::Unwritten;
        }
        let mut io = session.lock_io().await;
        let mut rounds = 0;
        let written = loop {
            rounds += 1;
            session.lock_state().flush_now = true;
            let durable;
            (durable, io) = flush_session_locked(&session, workspace, self_writes, io).await;
            let mut st = session.lock_state();
            if session.closed.load(Ordering::SeqCst)
                || matches!(st.session_state, SessionState::Removed)
            {
                break MoveWrite::Nothing;
            }
            if durable && !st.session_state.is_dirty() {
                let left = st.set_session_state(SessionState::Removed);
                st.move_mark = Some(left);
                break MoveWrite::Leaving(Leaving {
                    session: Arc::clone(&session),
                    _io: io,
                });
            }
            // A write that failed, or met a conflict, keeps text from the
            // file; an edit taken after the write's capture is written in
            // another round, as a close writes it.
            if !durable || rounds == CLOSE_WRITE_ROUNDS {
                break MoveWrite::Unwritten;
            }
        };
        if let Err(error) = session.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
        }
        written
    }

    /// Route one raw watcher event into the affected session, if any.
    /// Every path-bearing event reconciles stat-first, `Removed`
    /// included: the flusher's atomic temp+rename surfaces a watcher
    /// `Removed` for the flushed path on every write, so absence must
    /// be confirmed against the disk (reconcile_session's exists probe)
    /// before a session routes into the removed flow. A rename
    /// reconciles both keys: the vacated source stats absent and lands
    /// in removed, the destination merges as a modify.
    pub async fn reconcile_event(&self, workspace: &Arc<Workspace>, event: WatchEvent) {
        match event.kind {
            WatchKind::Created | WatchKind::Modified | WatchKind::Removed => {
                if let Some(session) = event.path.as_deref().and_then(|p| self.get(p)) {
                    reconcile_session(&session, workspace).await;
                }
            }
            WatchKind::Renamed => {
                if let Some(session) = event.path.as_deref().and_then(|p| self.get(p)) {
                    reconcile_session(&session, workspace).await;
                }
                if let Some(session) = event.to.as_deref().and_then(|p| self.get(p)) {
                    reconcile_session(&session, workspace).await;
                }
            }
            WatchKind::ProviderError => self.reconcile_all(workspace).await,
        }
    }

    /// Stat-and-reconcile every live session; the answer to a lagged
    /// or unreliable watch stream.
    pub async fn reconcile_all(&self, workspace: &Arc<Workspace>) {
        for session in self.sessions_snapshot() {
            reconcile_session(&session, workspace).await;
        }
    }

    /// Re-observe sessions holding an uncorroborated disk observation
    /// (a pending fold or a pending removal). Runs on the flusher tick
    /// so a stable observation settles within roughly CORROBORATE_AFTER
    /// plus one tick, without the reconciler ever sleeping.
    pub async fn reconcile_pending(&self, workspace: &Arc<Workspace>) {
        for session in self.sessions_snapshot() {
            let pending = {
                let st = session.lock_state();
                st.session_state.has_observation()
            };
            if pending {
                reconcile_session(&session, workspace).await;
            }
        }
    }
}

/// What a move's write of the live session at a path left
/// ([`DocRegistry::write_for_move`]).
pub(crate) enum MoveWrite {
    /// No live session is there, or it is closed or already removed: the
    /// move takes nothing of it.
    Nothing,
    /// The session still holds text its file lacks: the move must not go
    /// ahead.
    Unwritten,
    /// The session's text is in its file, and the session is marked removed
    /// until the move settles it.
    Leaving(Leaving),
}

/// A session a move of its file wrote and marked removed, with its io lock,
/// until the move settles it once its rename is done or has failed. Marked,
/// it takes no push (refused `moving`) and no classic write and serves no
/// read, and its pages are told nothing until the move settles it.
///
/// Dropped unsettled (a move's job that never ran, or panicked), it takes
/// its mark back: the session is as it was, and the watcher's report of its
/// path settles it as any change on disk.
pub(crate) struct Leaving {
    session: Arc<DocSession>,
    _io: IoGuard,
}

impl Leaving {
    /// The path of the session's file.
    pub(crate) fn path(&self) -> &str {
        &self.session.path
    }

    /// The move is done with the file. `gone` says no file is at the
    /// session's path any more: the session stays removed, with no conflict
    /// and no record, and tells its pages so. Otherwise the file is still
    /// there (the rename failed), and the session is as it was before the
    /// mark, its pages told nothing.
    pub(crate) fn settle(self, gone: bool) {
        let mut st = self.session.lock_state();
        if let Some(left) = st.move_mark.take() {
            st.set_session_state(left);
            if gone {
                DocSession::removed_locked(&mut st);
            }
        }
    }
}

impl Drop for Leaving {
    fn drop(&mut self) {
        let mut st = self.session.lock_state();
        if let Some(left) = st.move_mark.take() {
            st.set_session_state(left);
        }
    }
}

/// [`DocRegistry::load_recoveries_with`] for one path, in the job that owns
/// its lock, on the blocking pool ([`load_pair`]): the session of a pair that
/// holds text its file lacks, detached. A pair that settles clean builds
/// nothing and is removed. The drafts it keeps and the files it sets aside
/// are told of in `notices` before it returns. The session it builds is the
/// caller's to insert, under the same lock.
fn load_recovery(
    workspace: &Arc<Workspace>,
    path: &str,
    gone: GoneFiles,
    notices: &Mutex<Vec<KeptNotice>>,
) -> Option<DocSession> {
    match load_pair(workspace, path, Loader::Open(gone), notices) {
        Loaded::Refused(_) | Loaded::Left | Loaded::NoPair { .. } => None,
        Loaded::Built(_, Settled::Clean) => None,
        Loaded::Built(session, Settled::Held | Settled::Merged) => {
            session
                .detached_at
                .store(now_unix_millis(), Ordering::Relaxed);
            Some(*session)
        }
    }
}

/// Flush one session to disk: capture under the lock, CAS-write
/// outside it, commit the token. A CAS conflict means the disk changed
/// under us: reconcile and retry once if authority and disk converge.
/// Other failures keep the session dirty; the content stays safe in
/// memory and in every client, every attachment hears the error from the
/// first failure on, and an attach hears the last one again while failures
/// persist. A conflicted session's flush writes nothing and says so.
///
/// Returns whether the state captured by this call settled durably:
/// true when the write committed, when there was nothing unflushed, or
/// when the CAS-conflict reconcile left authority and disk equal
/// (including the removed-file path, whose authoritative disk state is
/// deliberately "no file"). False means the write failed and the
/// session stays dirty, or an unresolved conflict prevents a flush;
/// the PUT divert turns those into an honest non-200 response.
/// The signal is race-free where a `dirty()` read would not be: a
/// concurrent push re-dirtying the session cannot retract a commit
/// that already happened.
pub(crate) async fn flush_session(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
) -> bool {
    let io = session.lock_io().await;
    let (durable, _io) = flush_session_locked(session, workspace, self_writes, io).await;
    if let Err(error) = session.persist_record(workspace).await {
        tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
    }
    durable
}

/// Write or remove each session's record for its state now, before any file
/// is written, so a write to the workspace that stalls keeps no text from
/// its record. A failure is logged and leaves the record pending.
async fn record_each(sessions: &[Arc<DocSession>], workspace: &Arc<Workspace>) {
    for session in sessions {
        if let Err(error) = session.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
        }
    }
}

/// How many times a close's write of one session runs while its writes
/// hold and the session still took newer text after them.
const CLOSE_WRITE_ROUNDS: usize = 3;

/// With the session's io lock held by the caller, whose guard it takes and
/// answers back: flush the session to `workspace` now, then run its record
/// step for the state that leaves. With no workspace nothing is written, and
/// the store holds what the last record step left, which the session's
/// record slot tells.
///
/// A record step that held while the session still holds newer text than it
/// recorded (a change after the capture: the session is unrecorded) runs
/// again, flush and record, up to [`CLOSE_WRITE_ROUNDS`] times: a close calls
/// a session's text unkept only when a write failed or the text never stopped
/// changing, not because one change landed between its writes.
async fn flush_and_record(
    session: &Arc<DocSession>,
    workspace: Option<&Arc<Workspace>>,
    self_writes: &SelfWrites,
    mut io: IoGuard,
) -> IoGuard {
    let Some(workspace) = workspace else {
        return io;
    };
    for _ in 0..CLOSE_WRITE_ROUNDS {
        session.lock_state().flush_now = true;
        io = flush_session_locked(session, workspace, self_writes, io)
            .await
            .1;
        if let Err(error) = session.persist_record(workspace).await {
            tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
            break;
        }
        let slot = session.record_slot.lock().await;
        if !slot.unrecorded(&session.lock_state()) {
            break;
        }
    }
    io
}

/// With the session's io lock held by the caller, whose guard it takes and
/// answers back: flush the session to `workspace` now, and say whether the
/// state it captured settled durably (as [`flush_session`] does).
///
/// In order, with the io lock held throughout:
///
/// 1. Settle first ([`settle_first`]): while the slot holds an intent, no new
///    capture is taken.
/// 2. Preflight and capture ([`DocSession::begin_flush`], `ensure_writable`):
///    the version and its text. A flush that fails its preflight writes no
///    intent.
/// 3. to 7. A task of its own ([`flush_task`]): the intent, durable before
///    the file, then the file's write and the writer's answer, each noted
///    and acted on under the slot.
///
/// The task owns the io lock's guard, which it hands back through its join
/// when it ends: a move or a close that goes on under the lock after the
/// flush holds it across the whole flush, with no other holder between. A
/// caller dropped meanwhile (a cancelled request, a socket task or a flusher
/// aborted at a grace's end) does not cancel the task, so the file's write,
/// what the session takes in from it and the record step that settles it
/// all land, and the guard goes when the task ends. Only a task that
/// panicked, or that its runtime stopped, gives its guard back by losing it,
/// and the guard is then taken again.
async fn flush_session_locked(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
    mut io: IoGuard,
) -> (bool, IoGuard) {
    for attempt in 0..2u32 {
        let settled;
        (settled, io) = settle_first(session, workspace, self_writes, io).await;
        if settled == Settle::Outstanding {
            // A published intent whose settlement is owed leaves the file
            // holding the text; any other leaves it not known.
            return (!session.holds_unwritten_text(), io);
        }
        let Some(job) = session.begin_flush() else {
            let conflicted = session
                .lock_state()
                .session_state
                .conflict_disk_mtime_ns()
                .is_some();
            if conflicted {
                // A conflict writes nothing, and a flush asked of it is a
                // write that did not happen: say so like any other.
                session.note_flush_failure(CONFLICT_FLUSH_ERROR.to_string());
            }
            return (!conflicted, io);
        };
        #[cfg(test)]
        session.wait_at_write_gate().await;
        // The canonical strict write preflight performs filesystem
        // syscalls, so keep the whole probe off the async runtime.
        // Reserve only after it succeeds; a write that did not happen
        // cancels.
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
        let expected_mtime_ns = job.expected_mtime_ns;
        let task = tokio::spawn(flush_task(
            Arc::clone(session),
            Arc::clone(workspace),
            job,
            attempt,
            io,
        ));
        let flushed = match task.await {
            Ok((flushed, back)) => {
                io = back;
                flushed
            }
            Err(join) => {
                // The task panicked, or a stopping runtime cancelled it: its
                // guard went with it, and the file may hold the text, so the
                // reservation stays.
                session.note_flush_failure(join.to_string());
                return (false, session.lock_io().await);
            }
        };
        match flushed {
            FlushWrite::Written => return (true, io),
            // A write that may have put its text at the name keeps its
            // reservation.
            FlushWrite::Failed { committed } => {
                if !committed {
                    self_writes.cancel(self_write);
                }
                return (false, io);
            }
            FlushWrite::Conflict { current_mtime_ns } => {
                self_writes.cancel(self_write);
                // Disk changed since our token: reconcile it, then
                // retry only if the state machine remains flushable.
                // A fold-in deferred for corroboration is not a failure:
                // the pending path owns convergence, so bail without
                // fanning an error.
                //
                // A conflict raised on a token that still MATCHES is the
                // `expected_disk` guard firing: something rewrote the bytes
                // without moving the timestamp (`rsync --times`, a restore
                // from backup, a coarse-granularity filesystem). The
                // reconcile's flush-echo guard reads that same matching
                // token as our own echo and returns without reading the
                // disk at all, so attempt 1 would replay the identical
                // rejected job. Force the read for exactly that case, so
                // the corroboration and merge path the conflict asked for
                // actually runs. A `force_read` flag rather than a parked
                // observation because only the read can say what to park.
                // (`scene_sessions` has no such hole: its echo guard
                // already reads and compares the bytes.)
                let force_read = current_mtime_ns == expected_mtime_ns;
                io = reconcile_session_locked(session, workspace, force_read, io).await;
                if session.lock_state().session_state.has_observation() {
                    return (false, io);
                }
            }
        }
    }
    // Unreachable: attempt 1 exits through an arm above (a second
    // consecutive WriteConflict takes the failure arm).
    (false, io)
}

/// Whether the first step of a flush ([`settle_first`]) left an intent
/// outstanding in the session's slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settle {
    /// The slot holds no intent: the flush goes on.
    Gone,
    /// The slot still holds one: the flush takes no capture.
    Outstanding,
}

/// Steps 3 to 7 of a flush of `session` ([`flush_session_locked`]), the
/// capture `job` taken: a task of its own, which owns `io` and answers it
/// back when it ends, and which its caller's drop does not cancel. Each
/// file and store write is a leaf job of the blocking pool, and every wait
/// for the slot is an await of this task: no thread of the pool waits for a
/// lock.
///
/// 3. Off every lock, on the pool: the length and the SHA-256 of the exact
///    bytes the writer is handed.
/// 5. Under the slot: the intent, durable in the store before the file
///    ([`DocSession::write_intent`]). Not `Done`: the flush fails and
///    nothing is published. `Done`: the slot notes it open and lets go, so
///    pushes go on during the write, and every record written while the
///    intent is outstanding carries it.
/// 6. The file's write with the reported writer, in a job that owns `io`
///    for the write, without the slot.
/// 7. Under one hold of the slot, the writer's answer is noted and acted on:
///    success runs [`DocSession::finish_flush`] and then the settlement, a
///    record step of the state that leaves; `No` withdraws an open intent
///    ([`DocSession::withdraw_intent`]), and one that may have published
///    stays, unless its creation could not be made whole on any attempt;
///    `Unknown` keeps the intent, now maybe published, without
///    `finish_flush`. The slot goes before a conflict's reconcile, which the
///    caller runs.
async fn flush_task(
    session: Arc<DocSession>,
    workspace: Arc<Workspace>,
    job: FlushJob,
    attempt: u32,
    io: IoGuard,
) -> (FlushWrite, IoGuard) {
    let FlushJob {
        text,
        expected_mtime_ns,
        expected_disk,
        epoch,
        baseline,
        overwrite,
    } = job;
    let hashed = {
        let text = Arc::clone(&text);
        tokio::task::spawn_blocking(move || journal::Intent::of(epoch, &text)).await
    };
    let intent = match hashed {
        Ok(intent) => intent,
        Err(join) => {
            session.note_flush_failure(join.to_string());
            return (FlushWrite::Failed { committed: false }, io);
        }
    };
    // No limit of a shrinking publication is taken here: the intent is
    // written whatever the capture's length, and the budget moves at
    // `finish_flush` alone.
    let held = SlotHeld::new(
        Arc::clone(&session.record_slot).lock_owned().await,
        Arc::clone(&session),
    );
    let failed = match session.write_intent(held, &workspace, &intent).await {
        (Some(mut held), Ok(())) => {
            held.slot.intent = Some(Box::new(SlotIntent {
                intent: intent.clone(),
                bytes: Arc::clone(&text),
                overwrite,
                over: Over::Baseline(baseline),
                note: IntentNote::Open,
            }));
            None
        }
        (_, Err(error)) => Some(error),
        (None, Ok(())) => Some("the intent's record task failed".to_string()),
    };
    if let Some(error) = failed {
        session.note_flush_failure(error);
        return (FlushWrite::Failed { committed: false }, io);
    }
    let ws = Arc::clone(&workspace);
    let path = session.path.clone();
    let content = Arc::clone(&text);
    #[cfg(test)]
    let writer = Arc::clone(&session);
    #[cfg(test)]
    let file_write_gate = Arc::new(Mutex::new(
        session
            .file_write_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take(),
    ));
    #[cfg(test)]
    let job_gate = Arc::clone(&file_write_gate);
    let answered = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if writer.fail_after_preflight.swap(false, Ordering::Relaxed) {
            let target = ws.root().join(&path);
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::create_dir(&target);
        }
        let answer = ws.write_text_if_unchanged_reported(
            &path,
            expected_mtime_ns,
            expected_disk.as_deref(),
            &content,
        );
        #[cfg(test)]
        if let Some(gate) = job_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|_| answer.is_ok())
        {
            gate.hold();
        }
        (answer, io)
    })
    .await;
    let (answer, io) = match answered {
        Ok(answered) => answered,
        Err(join) => {
            // The write's job panicked, or a stopping runtime cancelled it:
            // its guard went with it, and the file may hold the text. The
            // intent stays open, and the next holder of the io lock finds it
            // so with no flush running.
            session.note_flush_failure(join.to_string());
            return (
                FlushWrite::Failed { committed: true },
                session.lock_io().await,
            );
        }
    };
    #[cfg(test)]
    if let Some(gate) = file_write_gate
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        gate.landed();
    }
    let mut held = SlotHeld::new(
        Arc::clone(&session.record_slot).lock_owned().await,
        Arc::clone(&session),
    );
    let ours = held
        .slot
        .intent
        .as_ref()
        .is_some_and(|held| held.intent == intent);
    match answer {
        Ok(stat) => {
            session.finish_flush(&mut held.slot, epoch, &stat, &text);
            if let (_, Err(error)) = session
                .step_and_clean(held, &workspace, Recording::Always)
                .await
            {
                tracing::warn!(
                    path = session.path,
                    %error,
                    "a published flush's settlement is not done; the next pass tries again"
                );
            }
            (FlushWrite::Written, io)
        }
        Err(WriteFailure {
            error,
            published: Published::Unknown,
        }) => {
            if let Some(held) = held.slot.intent.as_mut().filter(|_| ours) {
                held.note = IntentNote::MaybePublished;
            }
            drop(held);
            session.note_flush_failure(error.to_string());
            (FlushWrite::Failed { committed: true }, io)
        }
        Err(WriteFailure {
            error,
            published: Published::No,
        }) => {
            // An intent that an attempt may have published is never
            // withdrawn: a `cancel` tells a load that the file was never
            // chan's own write, and with that attempt's bytes on disk the load
            // would read chan's own text as an outside edit. A creation the
            // filesystem cannot make whole put nothing at the name on any
            // attempt.
            let withdraw = ours
                && (held.slot.intent_note() == Some(IntentNote::Open)
                    || matches!(error, ChanError::NoReplaceUnsupported { .. }));
            if withdraw {
                session.withdraw_intent(held, &workspace, &intent).await;
            } else {
                drop(held);
            }
            match error {
                ChanError::WriteConflict { current_mtime_ns } if attempt == 0 => {
                    (FlushWrite::Conflict { current_mtime_ns }, io)
                }
                error => {
                    session.note_flush_failure(error.to_string());
                    (FlushWrite::Failed { committed: false }, io)
                }
            }
        }
    }
}

/// Step 1 of a flush, and all the flusher's pass does first for a session
/// whose slot holds an intent: settle that intent, under `io`, before
/// anything else. A published intent's settlement, not `Done` before, runs
/// again. An open intent found here has no flush running, since a flush
/// holds the io lock from its capture to its end: its flush was stopped with
/// the runtime or lost its job, so it is noted maybe published, and nothing
/// had to run where that flush stopped. A maybe-published intent is settled
/// by [`settle_maybe_published`].
async fn settle_first(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
    io: IoGuard,
) -> (Settle, IoGuard) {
    let mut held = SlotHeld::new(
        Arc::clone(&session.record_slot).lock_owned().await,
        Arc::clone(session),
    );
    match held.slot.intent_note() {
        None => (Settle::Gone, io),
        Some(IntentNote::Published) => {
            let (held, _) = session
                .step_and_clean(held, workspace, Recording::Always)
                .await;
            let left = held.is_none_or(|held| held.slot.intent.is_some());
            (
                if left {
                    Settle::Outstanding
                } else {
                    Settle::Gone
                },
                io,
            )
        }
        Some(IntentNote::Open | IntentNote::MaybePublished) => {
            if let Some(found) = held.slot.intent.as_mut() {
                found.note = IntentNote::MaybePublished;
            }
            drop(held);
            settle_maybe_published(session, workspace, self_writes, io).await
        }
    }
}

/// Settle the maybe-published intent `session`'s slot holds, under `io`,
/// with the slot free. It settles nothing: nothing is looked at or written,
/// the intent stays outstanding, and the session takes no new capture and
/// stays due on every pass.
async fn settle_maybe_published(
    _session: &Arc<DocSession>,
    _workspace: &Arc<Workspace>,
    _self_writes: &SelfWrites,
    io: IoGuard,
) -> (Settle, IoGuard) {
    (Settle::Outstanding, io)
}

/// The flusher pass's settle of the intent `session`'s slot holds, under its
/// io lock ([`settle_first`]), before the pass flushes the session or takes
/// its record step.
async fn settle_session(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    self_writes: &SelfWrites,
) -> Settle {
    let io = session.lock_io().await;
    settle_first(session, workspace, self_writes, io).await.0
}

/// Whether a regular file is at `path` now, for an attach that found a
/// removed session there. A look that fails finds none.
pub(crate) async fn file_is_back(workspace: &Arc<Workspace>, path: &str) -> bool {
    let (workspace, path) = (Arc::clone(workspace), path.to_string());
    tokio::task::spawn_blocking(move || {
        matches!(
            workspace.classify_workspace_path(&path),
            Ok(chan_workspace::WorkspacePath::Regular(_))
        )
    })
    .await
    .unwrap_or(false)
}

/// Bring one session in line with the disk: an unchanged token or a
/// read matching the session's own recent disk content is our flush
/// echo (adopt the token, keep the authority); equal content adopts
/// the token silently; clean divergent content becomes a `$disk`
/// update, while dirty divergence enters the three-way merge gate only
/// once corroborated (a lying read must never destroy live state); a
/// vanished file routes into the removed path after absence
/// corroborates. Unreadable content (non-UTF-8, oversized) enters a
/// retained conflict instead of risking authority loss, except in a
/// removed session, which let its text go with its file and stays
/// removed over a file it cannot read, and in a conflicted one, which
/// takes it in as its disk side once it holds.
pub(crate) async fn reconcile_session(session: &Arc<DocSession>, workspace: &Arc<Workspace>) {
    let io = session.lock_io().await;
    let _io = reconcile_session_locked(session, workspace, false, io).await;
    if let Err(error) = session.persist_record(workspace).await {
        tracing::warn!(error = %error, path = %session.path, "persist document recovery failed");
    }
}

/// `force_read` skips the matching-token flush-echo guard below. Only the
/// CAS-conflict arm sets it, and only when the refusal came back carrying the
/// token the job wrote against: the bytes moved under a timestamp that did
/// not, so the token proves nothing and the read has to happen.
async fn reconcile_session_locked(
    session: &Arc<DocSession>,
    workspace: &Arc<Workspace>,
    force_read: bool,
    io: IoGuard,
) -> IoGuard {
    if session.closed.load(Ordering::Relaxed) {
        return io;
    }
    let ws = Arc::clone(workspace);
    let stat_path = session.path.clone();
    let stat = match tokio::task::spawn_blocking(move || ws.stat(&stat_path)).await {
        Ok(Ok(stat)) => stat,
        Ok(Err(_)) => {
            let ws = Arc::clone(workspace);
            let probe_path = session.path.clone();
            // `try_exists`, not `exists`: `exists` collapses every errno into
            // false, so a stalled network mount answering ENOTCONN would read
            // as "the user deleted this file" and mark the session removed.
            // An unreachable root is unknown, and unknown holds.
            let exists =
                tokio::task::spawn_blocking(move || ws.try_exists(&probe_path).unwrap_or(true))
                    .await
                    .unwrap_or(true);
            let mut st = session.lock_state();
            if exists {
                if st.session_state.removal_observation().is_some() {
                    st.session_state.clear_observation();
                }
                st.session_state.clear_conflict_observation();
                return io;
            }
            // Absence must corroborate: a non-atomic replace (FUSE
            // rename as delete + create) vanishes the path for real
            // milliseconds-to-seconds, and firing `removed` at the
            // clients mid-typing tears down their session state.
            if matches!(st.session_state, SessionState::Conflicted(_)) {
                // A conflicted session corroborates absence through its
                // own pending slot (observe_removal is a deliberate
                // no-op there); once held, mark_removed's dirty path
                // refreshes the retained side to the removal marker so
                // resolve stops offering a ghost disk side.
                let marker = content_hash(REMOVED_DISK_MARKER);
                let held = matches!(
                    st.session_state.conflict_observation(),
                    Some((h, m, seen))
                        if h == marker && m.is_none() && seen.elapsed() >= CORROBORATE_AFTER
                );
                let same = matches!(
                    st.session_state.conflict_observation(),
                    Some((h, m, _)) if h == marker && m.is_none()
                );
                if held {
                    drop(st);
                    session.mark_removed();
                } else if !same {
                    st.session_state.observe_conflict_content(marker, None);
                }
                return io;
            }
            match st.session_state.removal_observation() {
                Some(first) if first.elapsed() >= CORROBORATE_AFTER => {
                    drop(st);
                    session.mark_removed();
                }
                Some(_) => {}
                None => st.session_state.observe_removal(),
            }
            return io;
        }
        Err(_) => return io,
    };
    {
        let mut st = session.lock_state();
        if st.session_state.removal_observation().is_some() {
            st.session_state.clear_observation();
        }
        // A matching token normally settles the event as our own flush
        // echo. Not while an observation is pending, though: a refused
        // empty read adopts the token below to keep CAS writes viable,
        // and settling here would end the corroboration that folds an
        // honest truncation in once the guards lapse. A conflicted
        // session always reads: its token predates the conflict, and
        // the retained disk side below must track the live disk. Nor
        // when the caller already has proof the token is lying
        // (`force_read`).
        if !force_read
            && !matches!(st.session_state, SessionState::Conflicted(_))
            && stat.mtime_ns.is_some()
            && stat.mtime_ns == st.flushed_mtime_ns
            && st.session_state.content_observation().is_none()
        {
            return io;
        }
    }
    let ws = Arc::clone(workspace);
    let read_path = session.path.clone();
    let (disk_text, disk_stat) =
        match tokio::task::spawn_blocking(move || ws.read_text_with_stat(&read_path)).await {
            Ok(Ok(read)) => read,
            Ok(Err(e)) => {
                let mut st = session.lock_state();
                if matches!(st.session_state, SessionState::Conflicted(_)) {
                    // A file it cannot read as text is a disk side too, or
                    // no resolution could ever be asked of it. Its marker
                    // names its size, time and failure, so it is taken in
                    // as any change is, once it holds steady.
                    let hash = unreadable_disk_hash(&stat, &e);
                    reconcile_conflicted_locked(&mut st, None, &stat, hash);
                    return io;
                }
                if matches!(st.session_state, SessionState::Removed) {
                    // The session let its text go with its file. A file
                    // back at the path that it cannot read is not that
                    // text's, and a conflict over it would bring the text
                    // back: it stays removed and holds no record, and a
                    // read goes to the disk, which reports the file as any
                    // file it cannot read.
                    return io;
                }
                tracing::warn!(
                    error = %e,
                    path = %session.path,
                    "doc session reconcile read failed; entering conflict"
                );
                DocSession::enter_conflict_locked(
                    &mut st,
                    unreadable_disk_hash(&stat, &e),
                    stat.mtime_ns,
                );
                return io;
            }
            Err(_) => return io,
        };
    let disk_verbatim = !disk_text.contains('\r');
    let disk_text = normalize_lf(disk_text);
    let hash = content_hash(&disk_text);
    // Every path that folds the disk text in leaves this block, and the
    // state lock with it, before the fold, saying whether the read has held;
    // the others return.
    let corroborated = 'fold: {
        let mut st = session.lock_state();
        if matches!(st.session_state, SessionState::Conflicted(_)) {
            reconcile_conflicted_locked(
                &mut st,
                Some((disk_text, disk_verbatim)),
                &disk_stat,
                hash,
            );
            return io;
        }
        // A file back at a removed session's path is the person's (Save here,
        // a checkout), even when it holds the bytes of the session's last
        // flush: never an echo, so it folds the session back to clean below.
        if !matches!(st.session_state, SessionState::Removed) && st.disk_echo.contains(hash) {
            // Our own bytes under a re-stamped mtime (async-committing
            // fs) or a stale read serving a recent flush back: adopt
            // the token so the next CAS write succeeds and keep the
            // authority text. Divergent bytes stay scheduled: if they
            // are still on disk after the ring entry expires, they are
            // durable external state and must fold normally.
            st.flushed_mtime_ns = disk_stat.mtime_ns;
            st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
            if disk_text == st.text {
                st.session_state.clear_observation();
            } else if !matches!(
                st.session_state.content_observation(),
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            ) {
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return io;
        }
        if disk_text == st.text {
            // Equal content: merge_disk's silent-adopt branch.
            break 'fold false;
        }
        // A removed session holds no text of its own, so the guards below
        // have nothing to protect in it: the file back at its path, an empty
        // one included, folds in as it is, and a read serves that file
        // rather than the text the session held before the removal.
        if matches!(st.session_state, SessionState::Removed) {
            break 'fold false;
        }
        let dirty = st.session_state.is_dirty();
        if disk_text.is_empty() && (dirty || st.disk_echo.any_recent_write()) {
            // An empty read right after our own writes is the classic
            // in-flight-upload placeholder; folding it in blanks every
            // client and the next flush persists the blank. Refuse the
            // merge while the session is dirty or the ring is fresh,
            // but ADOPT the token: the next CAS flush then restores
            // the authority content over the suspect empty file (the
            // live session wins). The observation stays pending so the
            // flusher tick re-checks; an honest truncation folds in
            // through the corroboration below once the ring TTL lapses
            // on an idle session.
            st.flushed_mtime_ns = disk_stat.mtime_ns;
            st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
            if !matches!(
                st.session_state.content_observation(),
                Some((pending_hash, pending_mtime, _))
                    if pending_hash == hash && pending_mtime == disk_stat.mtime_ns
            ) {
                tracing::warn!(
                    path = %session.path,
                    "doc session reconcile refused an uncorroborated empty read"
                );
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return io;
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
                break 'fold true;
            }
            if !same_observation {
                st.session_state.observe_content(hash, disk_stat.mtime_ns);
            }
            return io;
        }
        // Clean session, non-empty divergent content: an ordinary external
        // edit; fold it in immediately.
        false
    };
    session
        .merge_disk(disk_text, &disk_stat, disk_verbatim, corroborated, io)
        .await
}

/// A conflicted session's reconcile: authority, baseline, and flushing
/// stay frozen until the user resolves, but the RETAINED disk side must
/// track the live disk or the resolve UI offers a ghost. Divergence
/// from the retained capture corroborates exactly like the dirty-path
/// fold-in; once corroborated, a disk that converged on the authority
/// collapses the conflict to clean, a disk restored to the baseline
/// collapses it to dirty (the flusher resumes), and anything else
/// refreshes the retained side in place. The retained bytes at another
/// time take that time at once. Every change of the retained side is
/// fanned as a `conflict` frame naming its time.
///
/// `disk` is the file's text, its line ends folded, and whether that is
/// byte for byte the file; `None` for a file it could not read as text,
/// whose side `hash` names by the marker of its size, time and failure.
/// Such a file is taken in as the retained side once it holds, as any other
/// change is, and it holds neither side's text, so it never ends the
/// conflict: an overwrite writes the session's text over it.
fn reconcile_conflicted_locked(
    st: &mut DocState,
    disk: Option<(String, bool)>,
    disk_stat: &FileStat,
    hash: u64,
) {
    let retained = match &st.session_state {
        SessionState::Conflicted(conflict) => conflict.disk_version,
        _ => return,
    };
    if hash == retained {
        // Disk still holds the retained side. Adopt the fresh token
        // anyway: a same-bytes rewrite (touch, no-op formatter save)
        // bumps only the mtime, and "Keep mine" CAS-writes against the
        // retained token, so a stale one turns the overwrite into a
        // guaranteed first-click 409. The pages hear the new time: an
        // overwrite names the time its page was told, and one naming the
        // old time is refused for as long as the conflict stands.
        let SessionState::Conflicted(conflict) = &mut st.session_state else {
            return;
        };
        conflict.pending = None;
        if conflict.disk_mtime_ns != disk_stat.mtime_ns {
            conflict.disk_mtime_ns = disk_stat.mtime_ns;
            let frame = held_conflict_frame(conflict);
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
    let Some((disk_text, disk_verbatim)) = disk else {
        DocSession::enter_conflict_locked(st, hash, disk_stat.mtime_ns);
        return;
    };
    if disk_text == st.text {
        // The external writer converged on the live authority: the
        // divergence is gone and the conflict evaporates.
        st.disk_echo.note_adopted(hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        st.baseline = DurableBaseline {
            content: disk_text,
            content_hash: hash,
            mtime_ns: disk_stat.mtime_ns,
            authority_version: st.version,
            verbatim: disk_verbatim,
        };
        st.write_budget = semantic_write_budget(Some(disk_stat.size));
        st.set_session_state(SessionState::Clean);
        st.clear_flush_failures();
        let frame = ended_conflict_frame(disk_stat.mtime_ns);
        st.fan(&frame);
        let frame = flush_frame(st);
        st.fan(&frame);
        return;
    }
    if disk_text == st.baseline.content {
        // The external edit was undone: an ordinary dirty session
        // again; the flusher resumes writing the authority under the
        // observed token.
        st.disk_echo.note_adopted(hash);
        st.flushed_mtime_ns = disk_stat.mtime_ns;
        st.flushed_size = disk_stat.mtime_ns.map(|_| disk_stat.size);
        st.set_session_state(SessionState::Dirty {
            since: Instant::now(),
        });
        st.flush_now = true;
        st.clear_flush_failures();
        let frame = ended_conflict_frame(disk_stat.mtime_ns);
        st.fan(&frame);
        return;
    }
    // Still divergent, but the disk moved on: refresh the retained
    // side so a resolve adopts what is really there. Fans the conflict
    // frame itself (the disk hash changed, so this is never a silent
    // re-entry).
    DocSession::enter_conflict_locked(st, hash, disk_stat.mtime_ns);
}

/// What a session task found in the workspace cell without waiting for it.
pub(crate) enum CellRead {
    /// A writer holds the cell or waits for it: a storage reset or a metadata
    /// import swaps the workspace under the write guard, for as long as its
    /// drain, its operation and its reopen take.
    Held,
    /// The cell holds no workspace.
    Empty,
    Workspace(Arc<Workspace>),
}

/// Look into the workspace cell without waiting for it. The session tasks
/// run on the async runtime's workers, and a worker that waits for the cell
/// is lost to every request for as long as a reset or an import holds it.
pub(crate) fn read_cell(cell: &WorkspaceCellLock) -> CellRead {
    match cell.try_read() {
        Ok(cell) => cell.as_ref().map_or(CellRead::Empty, |cell| {
            CellRead::Workspace(cell.workspace.clone())
        }),
        Err(_) => CellRead::Held,
    }
}

/// How often a session task looks again into a cell it found held.
pub(crate) const CELL_RETRY: Duration = Duration::from_millis(25);

/// How long a flusher told to stop has looked into a held cell when it says
/// so in the log. It is no bound: the flusher keeps looking.
#[cfg(not(test))]
pub(crate) const STOP_CELL_WARN_AFTER: Duration = Duration::from_secs(3);
#[cfg(test)]
pub(crate) const STOP_CELL_WARN_AFTER: Duration = Duration::from_secs(1);

/// [`read_cell`] for a flusher told to stop: the workspace of a cell that no
/// writer holds, or `None` when that cell is empty. While the cell is held
/// it looks again every [`CELL_RETRY`], for as long as the hold lasts. It
/// sleeps between looks and never waits on the cell itself, so it keeps no
/// worker and ends when its task is aborted. `still_held` runs once, at the
/// first look that finds the cell held `warn_after` into the wait.
pub(crate) async fn read_cell_once_let_go(
    cell: &WorkspaceCellLock,
    warn_after: Duration,
    mut still_held: impl FnMut(),
) -> Option<Arc<Workspace>> {
    let warn_at = tokio::time::Instant::now() + warn_after;
    let mut warned = false;
    loop {
        match read_cell(cell) {
            CellRead::Workspace(workspace) => return Some(workspace),
            CellRead::Empty => return None,
            CellRead::Held => {
                if !warned && tokio::time::Instant::now() >= warn_at {
                    warned = true;
                    still_held();
                }
                tokio::time::sleep(CELL_RETRY).await;
            }
        }
    }
}

/// The background flusher: debounced dirty-session writes, detach
/// flushes, the detach-grace reaper, and the flush-all on shutdown.
/// Spawned once in build_app next to the other long-lived tasks.
///
/// A tick that finds the workspace cell held does its flushes at a later
/// tick. Told to stop beside a held cell, it looks again every `CELL_RETRY`
/// until the cell can be read, then flushes and closes its sessions as it
/// does beside a free one, and says in the log that it is still looking
/// once `STOP_CELL_WARN_AFTER` has passed. The reset or the import that
/// holds the cell flushes and closes the sessions itself only once its
/// first wait has ended with no other owner of the workspace. One whose
/// first wait ends busy flushes and closes them too when it reads the stop
/// signal as it lets the cell go; when the stop lands after that read, the
/// cell is let go with every session as it was and the flusher is the only
/// one left to flush them. Nothing here bounds the looking: the tenant's
/// task owner aborts a flusher that has not ended by the end of its
/// shutdown grace, which is why a route that sees the stop does not leave
/// its sessions to the flusher.
pub fn spawn_flusher(
    registry: Arc<DocRegistry>,
    workspace_cell: Arc<WorkspaceCellLock>,
    self_writes: Arc<SelfWrites>,
    mut shutdown_rx: watch::Receiver<bool>,
    records_first: Option<Arc<crate::collab_sessions::RecordsFirst>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = registry.flush_wake.notified() => {}
                _ = tokio::time::sleep(FLUSH_TICK) => {}
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        let ws = read_cell_once_let_go(
                            &workspace_cell,
                            STOP_CELL_WARN_AFTER,
                            || {
                                tracing::warn!(
                                    sessions = registry.sessions_snapshot().len(),
                                    held_for = ?STOP_CELL_WARN_AFTER,
                                    "workspace cell still held at shutdown; the document \
                                     flusher keeps looking and flushes its sessions once the \
                                     cell is let go"
                                );
                            },
                        )
                        .await;
                        // The records of both kinds come before either
                        // kind's files; a flusher with no partner records
                        // its own registry's.
                        match &records_first {
                            Some(first) => first.take(ws.as_ref()).await,
                            None => {
                                if let Some(ws) = &ws {
                                    registry.record_all(ws).await;
                                }
                            }
                        }
                        // A flusher with no partner closes as at an exit.
                        let stop = records_first
                            .as_ref()
                            .map_or(StopKind::Exit, |first| first.stop_kind());
                        let closed = registry
                            .close_all_at_shutdown(ws.as_ref(), &self_writes, stop)
                            .await;
                        if !closed.lost.is_empty() {
                            tracing::warn!(
                                lost = ?closed.lost,
                                "at shutdown, document text reached neither its file nor a \
                                 recovery copy; its pages were told it is lost on the server"
                            );
                        }
                        return;
                    }
                }
            }
            if let CellRead::Workspace(ws) = read_cell(&workspace_cell) {
                registry.flush_pass(&ws, &self_writes).await;
                registry.reconcile_pending(&ws).await;
            }
            registry.reap_pass();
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
/// can be read, so no event's effect is lost to the hold.
pub fn spawn_reconciler(
    registry: Arc<DocRegistry>,
    workspace_cell: Arc<WorkspaceCellLock>,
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
            match read_cell(&workspace_cell) {
                CellRead::Held => owes_all = true,
                // The route that left the cell empty closed every session.
                CellRead::Empty => owes_all = false,
                CellRead::Workspace(ws) => {
                    if owes_all {
                        owes_all = false;
                        registry.reconcile_all(&ws).await;
                    } else if let Some(event) = event {
                        registry.reconcile_event(&ws, event).await;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
pub(crate) async fn characterization_http_trace(
) -> crate::collab_sessions::characterization::HttpTrace {
    use crate::collab_sessions::characterization::{HttpOutcomeTrace, HttpTrace, HttpViewTrace};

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

    fn view(session: &DocSession, expected_conflict_token: Option<Option<i64>>) -> HttpViewTrace {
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

    let config = tempfile::tempdir().expect("config tempdir");
    let root = tempfile::tempdir().expect("workspace tempdir");
    let library =
        chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
    library
        .register_workspace(root.path())
        .expect("register workspace");
    let workspace = library.open_workspace(root.path()).expect("workspace");
    workspace.write_text("a.md", "base").expect("seed");
    let stat = workspace.stat("a.md").expect("seed stat");
    let session = Arc::new(DocSession::new("a.md", "base".into(), &stat));
    let initial_token = session.http_write_view().disk_mtime_ns;

    let precondition_required = outcome(
        session
            .apply_http_replace(
                &workspace,
                "$http",
                "local",
                WritePreconditions::default(),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .expect("precondition outcome"),
        initial_token,
    );
    let stale = outcome(
        session
            .apply_http_replace(
                &workspace,
                "$http",
                "local",
                WritePreconditions {
                    expected_mtime_ns: initial_token,
                    authority_version: Some(99),
                    ..WritePreconditions::default()
                },
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .expect("stale outcome"),
        initial_token,
    );

    workspace.write_text("a.md", "disk").expect("disk side");
    let disk_stat = workspace.stat("a.md").expect("disk stat");
    session.test_force_conflict("disk".into(), &disk_stat);
    let conflicted = outcome(
        session
            .apply_http_replace(
                &workspace,
                "$http",
                "local",
                WritePreconditions::default(),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .expect("conflict outcome"),
        disk_stat.mtime_ns,
    );
    let conflicted_view = view(&session, Some(disk_stat.mtime_ns));

    assert_eq!(
        session
            .reload_from_disk(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await,
        Resolution::Resolved
    );
    let reloaded_view = view(&session, None);

    session
        .apply_replace("$http", "disk local")
        .expect("local replacement");
    workspace
        .write_text("a.md", "disk external")
        .expect("second disk side");
    let second_disk_stat = workspace.stat("a.md").expect("second disk stat");
    session.test_force_conflict("disk external".into(), &second_disk_stat);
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

/// How long a test of a close waits for any one step of the schedule it
/// drives; one that does not come fails the test rather than hangs it.
#[cfg(test)]
pub(crate) const GATE_BOUND: Duration = Duration::from_secs(20);

/// Run the task `start` spawns while each record write or removal of
/// `session` is held at a gate, calling `at_gate` with the write's number,
/// from 1, at each one, and answer what the task returned once it ends.
#[cfg(test)]
pub(crate) async fn at_each_record_write<T: Send + 'static>(
    session: &Arc<DocSession>,
    start: impl FnOnce() -> tokio::task::JoinHandle<T>,
    at_gate: impl FnMut(usize),
) -> T {
    at_each_gate(|gate| session.test_hold_next_record(gate), start, at_gate).await
}

/// [`at_each_record_write`] for any session whose next record write
/// `install` holds at a gate. The first gate is in place before the task
/// starts, and each next one before the write held at the current one goes
/// on, so no write of the session passes ungated.
#[cfg(test)]
pub(crate) async fn at_each_gate<T: Send + 'static>(
    install: impl Fn(RecordGate),
    start: impl FnOnce() -> tokio::task::JoinHandle<T>,
    mut at_gate: impl FnMut(usize),
) -> T {
    let next_gate = || {
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        install(RecordGate {
            entered,
            release: released,
        });
        (at_record, release)
    };
    let (mut at_record, mut release) = next_gate();
    let mut task = start();
    let mut writes = 0;
    loop {
        tokio::select! {
            biased;
            done = &mut task => return done.expect("the task under test panicked"),
            entered = &mut at_record => {
                entered.expect("a record gate was dropped unentered");
                writes += 1;
                at_gate(writes);
                let (next_record, next_release) = next_gate();
                at_record = next_record;
                let _ = std::mem::replace(&mut release, next_release).send(());
            }
            () = tokio::time::sleep(GATE_BOUND) => {
                panic!("neither a record write nor the end of the task within {GATE_BOUND:?}")
            }
        }
    }
}

/// How long a test of the order of a close's steps holds a drawing's record
/// write while it watches for a write of a document's file, which the close
/// must not make before that record is written.
#[cfg(test)]
pub(crate) const DRAWING_RECORD_HELD: Duration = Duration::from_millis(1500);

/// Run the task `start` spawns, one that writes the records of documents and
/// drawings and then their files, and answer whether it wrote `document`'s
/// file before `drawing`'s record, beside what the task returned. Only steps
/// taken while `frozen` reads true count, which a flusher's tick is not: the
/// gates are put back for the task's own steps. The drawing's first counted
/// record write is held for [`DRAWING_RECORD_HELD`], and a write of the
/// document's file that comes meanwhile, or before it, is out of order.
/// Every gate is in place before the task starts. Panics when the task
/// writes no file of the document while frozen.
#[cfg(test)]
pub(crate) async fn wrote_a_document_before_a_drawings_record<T: Send + 'static>(
    document: &Arc<DocSession>,
    drawing: &Arc<crate::scene_sessions::SceneSession>,
    frozen: impl Fn() -> bool,
    start: impl FnOnce() -> tokio::task::JoinHandle<T>,
) -> (bool, T) {
    type Gate = (
        tokio::sync::oneshot::Receiver<()>,
        Option<tokio::sync::oneshot::Sender<()>>,
    );
    fn gate(install: impl FnOnce(RecordGate)) -> Gate {
        let (entered, at_step) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        install(RecordGate {
            entered,
            release: released,
        });
        (at_step, Some(release))
    }
    let write_gate = || gate(|g| document.test_hold_next_write(g));
    let record_gate = || gate(|g| drawing.test_hold_next_record(g));
    let (mut at_write, mut write_release) = write_gate();
    let (mut at_record, mut record_release) = record_gate();
    let mut task = start();
    let mut written = false;
    let mut recorded = false;
    let mut out_of_order = false;
    loop {
        tokio::select! {
            biased;
            done = &mut task => {
                let done = done.expect("the task under test panicked");
                assert!(written, "fixture: the task wrote no file of the document while frozen");
                return (out_of_order, done);
            }
            entered = &mut at_write, if !written => {
                entered.expect("a write gate was dropped unentered");
                if frozen() {
                    written = true;
                    out_of_order |= !recorded;
                } else {
                    let (next, release) = write_gate();
                    at_write = next;
                    let _ = std::mem::replace(&mut write_release, release).map(|r| r.send(()));
                    continue;
                }
                let _ = write_release.take().map(|r| r.send(()));
            }
            entered = &mut at_record, if !recorded => {
                entered.expect("a record gate was dropped unentered");
                if !frozen() {
                    let (next, release) = record_gate();
                    at_record = next;
                    let _ = std::mem::replace(&mut record_release, release).map(|r| r.send(()));
                    continue;
                }
                // The drawing's record write is held: no write of the
                // document's file may come meanwhile.
                let held_until = tokio::time::Instant::now() + DRAWING_RECORD_HELD;
                while !written {
                    tokio::select! {
                        entered = &mut at_write => {
                            entered.expect("a write gate was dropped unentered");
                            if frozen() {
                                written = true;
                                out_of_order = true;
                                let _ = write_release.take().map(|r| r.send(()));
                            } else {
                                let (next, release) = write_gate();
                                at_write = next;
                                let _ = std::mem::replace(&mut write_release, release)
                                    .map(|r| r.send(()));
                            }
                        }
                        () = tokio::time::sleep_until(held_until) => break,
                    }
                }
                recorded = true;
                let _ = record_release.take().map(|r| r.send(()));
            }
            () = tokio::time::sleep(GATE_BOUND) => {
                panic!("neither a gated step nor the end of the task within {GATE_BOUND:?}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use changes::Section;
    use serde_json::{json, Value};
    use tempfile::TempDir;

    struct Fixture {
        _cfg: TempDir,
        root: TempDir,
        workspace: Arc<Workspace>,
        registry: Arc<DocRegistry>,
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
            registry: Arc::new(DocRegistry::new()),
            self_writes: SelfWrites::new(),
        }
    }

    impl Fixture {
        /// Stage an external edit: write the bytes, then move the file's
        /// mtime, so the divergence is the test's own input rather than a
        /// property of the filesystem clock.
        ///
        /// `Workspace::write_text` does not reliably move `mtime_ns` --
        /// two atomic writes to one path can land on the same nanosecond
        /// -- so a test that writes bytes alone is asserting against a
        /// divergence the session may never see. This is the construction
        /// `scene_sessions` settled on in v0.87.0 for the same hazard
        /// (`scene_sessions/mod.rs`, `external_write` / `advance_mtime`),
        /// copied rather than reinvented.
        fn external_write(&self, path: &str, content: &str) {
            self.workspace.write_text(path, content).unwrap();
            self.advance_mtime(path);
        }

        /// Stage an external edit that lands inside the window the
        /// session's token names: the bytes move, the timestamp does not.
        ///
        /// That is what an mtime-preserving writer does (`rsync --times`,
        /// a restore from backup, a tool that resets timestamps), and what
        /// a filesystem whose timestamp granularity is coarser than the
        /// gap between two writes does by itself. The session's CAS then
        /// refuses on `expected_disk` while its token still matches, which
        /// is the collision `expected_disk` exists to catch. Mirrored from
        /// `scene_sessions/mod.rs`'s `external_write_keeping_mtime`.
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

        /// Move `path`'s mtime strictly forward. Relative to the current
        /// value, so it outruns whatever the write stamped without
        /// depending on the clock having advanced at all -- which is why
        /// this replaces a sleep rather than shortening one.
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

    /// Attach as a client that names no session object: a first attach, or
    /// with `version` a resume, which, naming no object, gets a snapshot.
    async fn attach(
        fx: &Fixture,
        path: &str,
        window: &str,
        version: Option<u64>,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        attach_naming(fx, path, window, version, None).await
    }

    /// Attach as a client that resumes from `version` and names the session
    /// object `epoch` beside it.
    async fn attach_naming(
        fx: &Fixture,
        path: &str,
        window: &str,
        version: Option<u64>,
        epoch: Option<&str>,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        let mut handle = fx
            .registry
            .attach(
                &fx.workspace,
                path,
                window,
                version.map(|version| Resume { version, epoch }),
            )
            .await
            .expect("attach");
        let frames = handle.take_frames();
        (handle, frames)
    }

    /// Resume `path` from `version` as a client of this release does, naming
    /// the session object that holds the path.
    async fn resume(
        fx: &Fixture,
        path: &str,
        window: &str,
        version: u64,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        let epoch = fx
            .registry
            .get(path)
            .map(|session| session.epoch().to_string());
        attach_naming(fx, path, window, Some(version), epoch.as_deref()).await
    }

    /// A session an attach builds from its recovery record is built on the
    /// blocking pool, the record's merge with the disk included: on a runtime
    /// whose only worker is the test's own thread, the build runs on another.
    #[tokio::test]
    async fn an_attach_builds_a_session_from_its_record_on_the_blocking_pool() {
        let path = "built-on-the-pool.md";
        let fx = fixture(&[(path, "one\ntwo\n")]);
        leave_dirty_record_in(&fx.workspace, path, serde_json::json!([[0, "zero", ""], 8])).await;
        // The file moved on as well, so the build merges the two.
        fx.workspace.write_text(path, "one\ntwo\nthree\n").unwrap();
        let built = crate::collab_sessions::worked_on::watch(path);
        let (handle, _frames) = attach(&fx, path, "w1", None).await;
        assert_eq!(
            handle.session().authority_view().0,
            "zero\none\ntwo\nthree\n",
            "fixture: the record's text merged with the file's"
        );
        let thread = built
            .try_recv()
            .expect("the attach built the session from its record");
        assert_ne!(
            thread,
            std::thread::current().id(),
            "the attach built the session from its record on the runtime's worker"
        );
    }

    #[tokio::test]
    async fn corrupt_recovery_sidecar_falls_back_to_fresh_disk_open() {
        let fx = fixture(&[("a.md", "fresh disk")]);
        let sidecar = sidecar_record(&fx, "a.md");
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(sidecar, b"{not json").unwrap();

        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        assert_eq!(handle.session().authority_view().0, "fresh disk");
    }

    /// Where a document's recovery record lives: under the workspace's
    /// sidecar directory in the chan home, outside the workspace's tree.
    fn sidecar_record(fx: &Fixture, path: &str) -> std::path::PathBuf {
        fx.workspace
            .paths()
            .root
            .join("editor-sessions/v1/documents")
            .join(format!("{path}.json"))
    }

    #[tokio::test]
    async fn unsaved_authority_is_recorded_in_the_workspaces_sidecar() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        let record = sidecar_record(&fx, "a.md");
        assert!(
            record.is_file(),
            "the recovery record is not in the workspace's sidecar directory"
        );
        let record: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(record["authority"], "basex");
    }

    #[tokio::test]
    async fn recording_unsaved_authority_writes_no_chan_entry_into_the_workspace() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        assert!(
            !fx.root.path().join(".chan").exists(),
            "recording unsaved authority wrote a .chan entry into the workspace"
        );
    }

    /// A record an earlier version left in the workspace's own tree is not
    /// read: a session opened beside it starts from the file on disk.
    #[tokio::test]
    async fn a_record_left_in_the_workspace_tree_offers_no_recovery() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle.session().apply_replace("c1", "basex").unwrap();
        let left = handle
            .session()
            .record_capture()
            .expect("a dirty session has a record");
        let old_place = fx
            .root
            .path()
            .join(".chan/editor-sessions/v1/documents/a.md.json");
        std::fs::create_dir_all(old_place.parent().unwrap()).unwrap();
        std::fs::write(&old_place, serde_json::to_vec(&left).unwrap()).unwrap();

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("attach beside the left record");
        assert_eq!(
            reopened.session().authority_view().0,
            "base",
            "a recovery record left in the workspace tree was offered"
        );
        assert!(old_place.is_file(), "the old record was deleted");
        assert!(
            !sidecar_record(&fx, "a.md").exists(),
            "the old record was migrated into the sidecar"
        );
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

    fn update(client: &str, changes: Value) -> UpdateJson {
        UpdateJson {
            client_id: client.into(),
            changes: serde_json::from_value(changes).expect("valid change set"),
        }
    }

    fn backdate_dirty(session: &Arc<DocSession>) {
        let mut st = session.lock_state();
        st.session_state = SessionState::Dirty {
            since: Instant::now()
                .checked_sub(DOC_FLUSH_DEBOUNCE + Duration::from_millis(50))
                .unwrap(),
        };
    }

    /// Age the pending disk observation past CORROBORATE_AFTER so the
    /// next reconcile treats it as corroborated.
    fn backdate_pending_fold(session: &Arc<DocSession>) {
        let mut st = session.lock_state();
        let pending = st
            .session_state
            .content_observation_mut()
            .expect("a pending fold to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    /// Age the pending conflicted-side observation past
    /// CORROBORATE_AFTER so the next reconcile refreshes the retained
    /// disk side.
    fn backdate_conflict_observation(session: &Arc<DocSession>) {
        let mut st = session.lock_state();
        let pending = st
            .session_state
            .conflict_observation_mut()
            .expect("a pending conflict observation to age");
        *pending = Instant::now()
            .checked_sub(CORROBORATE_AFTER + Duration::from_millis(50))
            .unwrap();
    }

    /// Age the pending absence past CORROBORATE_AFTER so the next
    /// reconcile confirms the removal.
    fn backdate_pending_removal(session: &Arc<DocSession>) {
        session.test_backdate_pending_removal();
    }

    #[tokio::test]
    async fn attach_snapshots_and_seeds_from_disk() {
        let fx = fixture(&[("a.md", "hello")]);
        let (_h, mut rx) = attach(&fx, "a.md", "win-1", None).await;
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        let snap = &frames[0];
        assert_eq!(snap["type"], "snapshot");
        assert_eq!(snap["path"], "a.md");
        assert_eq!(snap["version"], 0);
        assert_eq!(snap["doc"], "hello");
        assert_eq!(snap["dirty"], false);
        assert!(snap["mtime_ns"].is_string());
        assert_eq!(snap["cursors"], json!([]));
    }

    #[tokio::test]
    async fn merged_outcome_preserves_durable_baseline_through_observation() {
        let fx = fixture(&[("a.md", "left\nright\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session()
            .apply_replace("c1", "left local\nright\n")
            .unwrap();
        drain(&mut rx);

        let disk = "left\nright disk\n".to_string();
        std::fs::write(fx.root.path().join("a.md"), &disk).unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        let merged = "left local\nright disk\n".to_string();
        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Merged(merged.clone()));

        assert_eq!(ha.session().authority_view().0, merged);
        let mut st = ha.session().lock_state();
        assert!(matches!(st.session_state, SessionState::Dirty { .. }));
        assert_eq!(st.baseline.content, disk);
        assert_eq!(st.baseline.content_hash, content_hash(&disk));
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
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "local").unwrap();
        drain(&mut rx);

        let disk = "external".to_string();
        std::fs::write(fx.root.path().join("a.md"), &disk).unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Conflict);

        let first_id = {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("overlap must enter Conflicted");
            };
            assert_eq!(conflict.baseline_version, content_hash("base"));
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_mtime_ns, stat.mtime_ns);
            assert_eq!(conflict.disk_version, content_hash(&disk));
            assert_eq!(st.baseline.content, "base");
            assert_eq!(st.baseline.mtime_ns, st.flushed_mtime_ns);
            assert_eq!(st.baseline.authority_version, 0);
            conflict.id.clone()
        };

        ha.session()
            .apply_merge_outcome(disk.clone(), &stat, MergeOutcome::Conflict);
        ha.session().apply_replace("c2", "local continued").unwrap();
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
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "local").unwrap();
        drain(&mut rx);

        std::fs::write(fx.root.path().join("a.md"), "local").unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert!(matches!(st.session_state, SessionState::Clean));
        assert_eq!(st.baseline.content, "local");
        assert_eq!(st.baseline.content_hash, content_hash("local"));
        assert_eq!(st.baseline.mtime_ns, st.flushed_mtime_ns);
        assert_eq!(st.baseline.authority_version, st.version);
    }

    /// A session that holds no file time judges a write that names only its
    /// version and object by that version, held against what the write's
    /// route found at the path: nothing looked for is the missing
    /// precondition, a regular file is refused naming its time, and only no
    /// file lets the write apply. A refused write takes nothing.
    #[tokio::test]
    async fn a_version_only_write_applies_only_where_its_route_found_no_file() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().lock_state().flushed_mtime_ns = None;
        let epoch = ha.session().epoch().to_string();
        let named = |at_path| WritePreconditions {
            authority_version: Some(0),
            authority_epoch: Some(epoch.clone()),
            at_path,
            ..WritePreconditions::default()
        };
        let shape = |outcome| match outcome {
            HttpReplaceOutcome::Applied { version } => ("applied", version, None),
            HttpReplaceOutcome::PreconditionRequired {
                current_version,
                disk_mtime_ns,
            } => ("required", current_version, disk_mtime_ns),
            HttpReplaceOutcome::FileAtPath {
                current_version,
                disk_mtime_ns,
            } => ("file at path", current_version, disk_mtime_ns),
            _ => ("another answer", 0, None),
        };
        let mut answers = Vec::new();
        for at_path in [PathLook::NotLooked, PathLook::File { mtime_ns: Some(7) }] {
            let outcome = ha
                .session()
                .apply_http_replace(
                    &fx.workspace,
                    "$http",
                    "mine",
                    named(at_path),
                    &Freezes::default(),
                    Instant::now() + PUSH_RECORD_DEADLINE,
                )
                .await
                .unwrap();
            answers.push(shape(outcome));
        }
        assert_eq!(
            answers,
            [("required", 0, None), ("file at path", 0, Some(7))],
            "(answer, version, file time) for nothing looked for, then a file"
        );
        assert_eq!(
            (
                ha.session().authority_view().0,
                ha.session().lock_state().version,
                drain(&mut rx).len(),
            ),
            ("base".to_string(), 0, 0),
            "a refused write takes nothing"
        );

        let outcome = ha
            .session()
            .apply_http_replace(
                &fx.workspace,
                "$http",
                "mine",
                named(PathLook::NoFile),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        assert_eq!(shape(outcome), ("applied", 1, None));
        assert_eq!(ha.session().authority_view().0, "mine");
    }

    /// A whole-text replacement reaches the clients as one replaced span per
    /// changed line hunk, each over the hunk's whole lines. The line between
    /// two changed lines is retained, so a client's unconfirmed edit there
    /// maps exactly instead of being consumed by one span over everything
    /// between the first and the last difference. Both authors that replace
    /// whole text log it this way.
    #[tokio::test]
    async fn whole_text_replacements_log_one_span_per_line_hunk() {
        let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);

        let outcome = ha
            .session()
            .apply_http_replace(
                &fx.workspace,
                "$http",
                "ONE\ntwo\nthreE\n",
                current_preconditions(ha.session()),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "one update frame: {frames:?}");
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["version"], 0);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$http");
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([[4, "ONE", ""], 4, [6, "threE", ""]])
        );
        assert_eq!(ha.session().lock_state().version, 1);

        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        drain(&mut rx);
        fx.external_write("a.md", "ONE\ntwo!\nthreE\nfour\n");
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "ONE\ntwo!\nthreE\nfour\n");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "one update frame: {frames:?}");
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([4, [4, "two!", ""], 6, [0, "four", ""]])
        );
        assert_eq!(ha.session().lock_state().version, 2);
    }

    /// A write that names its base hash is judged by the text alone when it
    /// is checked again after its off-lock diff, so it is taken where the
    /// version moved meanwhile with the text back at its base (a peer's edit
    /// and its undo), as at its first look. The update it logs turns the text
    /// it replaces into the write's exactly.
    #[tokio::test]
    async fn a_base_hash_write_whose_version_moved_while_it_diffed_is_taken_exactly() {
        let base = "one\ntwo\nthree\n";
        let fx = fixture(&[("a.md", base)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let session = Arc::clone(ha.session());
        let preconditions = WritePreconditions {
            base_sha256: Some(chan_workspace::loaded_text_sha256(base)),
            ..current_preconditions(&session)
        };
        let mut moved = false;
        on_off_lock_diff(&session, move |session| {
            if !std::mem::replace(&mut moved, true) {
                session.apply_replace("peer", "one\nTWO\nthree\n").unwrap();
                session.apply_replace("peer", base).unwrap();
            }
        });
        let new = "one\ntwo\nthree\nfour\n";
        let outcome = session
            .apply_http_replace(
                &fx.workspace,
                "$http",
                new,
                preconditions,
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        let st = session.lock_state();
        let logged = st.log.back().expect("the write's update");
        let replayed = changes::apply(base, changes::utf16_len(base), &logged.changes)
            .map(|applied| applied.text)
            .ok();
        assert_eq!(
            (
                matches!(outcome, HttpReplaceOutcome::Applied { .. }),
                st.version,
                logged.client_id.as_str(),
                replayed,
                st.text.as_str(),
            ),
            (true, 3, "$http", Some(new.to_string()), new),
            "(taken, the version after a peer's edit, its undo and the write, the author of the \
             last update, that update applied to the text it replaced, the text)"
        );
    }

    /// The preconditions of an HTTP write that read the session's current
    /// version and disk token.
    fn current_preconditions(session: &DocSession) -> WritePreconditions {
        let view = session.http_write_view();
        WritePreconditions {
            expected_mtime: None,
            expected_mtime_ns: view.disk_mtime_ns,
            authority_version: Some(view.authority_version),
            authority_epoch: view.epoch,
            ..WritePreconditions::default()
        }
    }

    /// Run `probe` each time a whole-text replacement has diffed off the
    /// state lock, before it takes the lock again to commit.
    fn on_off_lock_diff(session: &DocSession, probe: impl FnMut(&DocSession) + Send + 'static) {
        *session
            .off_lock_probe
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(probe));
    }

    /// A probe that counts its runs and fails when the state lock is held.
    fn counting_probe(
        then: impl Fn(&DocSession, usize) + Send + 'static,
    ) -> (Arc<AtomicUsize>, impl FnMut(&DocSession) + Send + 'static) {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let probe = move |session: &DocSession| {
            assert!(
                session.state.try_lock().is_ok(),
                "the state lock is held while a replacement diffs"
            );
            then(session, counted.fetch_add(1, Ordering::SeqCst));
        };
        (runs, probe)
    }

    /// Removes its client id's diff hook when dropped, the test's panics
    /// included.
    struct DiffHookSet(&'static str);

    impl Drop for DiffHookSet {
        fn drop(&mut self) {
            DIFF_HOOKS
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|(id, _)| id != self.0);
        }
    }

    /// Run `hook` inside `synthetic_changes` each time it diffs for
    /// `client_id`, until the returned value drops.
    fn on_diff(client_id: &'static str, hook: impl FnMut() + Send + 'static) -> DiffHookSet {
        DIFF_HOOKS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((client_id.to_owned(), Box::new(hook)));
        DiffHookSet(client_id)
    }

    /// The write's diff runs while the state lock is free and on a thread of
    /// its own: inside the diff itself the lock can be taken, every time it
    /// diffs, and the diff is not on the runtime's one thread, which runs
    /// the write.
    #[tokio::test]
    async fn an_http_replacement_diffs_off_the_state_lock() {
        const WRITER: &str = "$http-diffs-off-the-lock";
        let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let session = Arc::downgrade(ha.session());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saw = Arc::clone(&seen);
        let _hook = on_diff(WRITER, move || {
            let free = session
                .upgrade()
                .is_some_and(|session| session.state.try_lock().is_ok());
            saw.lock()
                .unwrap()
                .push((free, std::thread::current().id()));
        });

        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            ha.session().apply_http_replace(
                &fx.workspace,
                WRITER,
                "one\nTWO\nthree\n",
                current_preconditions(ha.session()),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            ),
        )
        .await
        .expect("the write settles")
        .unwrap();
        let seen = seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the write never diffed");
        assert!(
            seen.iter().all(|&(free, _)| free),
            "the state lock is held while the write diffs: {seen:?}"
        );
        let runtime = std::thread::current().id();
        assert!(
            seen.iter().all(|&(_, thread)| thread != runtime),
            "the write diffs on the runtime's thread: {seen:?}"
        );
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], WRITER);
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([4, [4, "TWO", ""], 6])
        );
    }

    /// An update that lands while the write diffs moves the version the
    /// write named: the write is answered stale and logs nothing.
    #[tokio::test]
    async fn an_http_replacement_whose_session_moves_while_it_diffs_is_stale() {
        let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, _| {
            session
                .apply_replace("peer", "one\ntwo\nthree\nfour\n")
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        let outcome = ha
            .session()
            .apply_http_replace(
                &fx.workspace,
                "$http",
                "one\nTWO\nthree\n",
                current_preconditions(ha.session()),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                HttpReplaceOutcome::Stale {
                    current_version: 1,
                    ..
                }
            ),
            "the write is not answered stale"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(ha.session().authority_view().0, "one\ntwo\nthree\nfour\n");
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "only the peer's update: {frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "peer");
    }

    /// A peer's edit that lands while a clean session's disk change diffs
    /// makes the session dirty, and a read merges into dirty text only once
    /// it has held: the fold merges nothing and records the read, and the
    /// reconcile after it has held merges it, so the peer's edit survives
    /// and the update applies to the text the session then holds.
    #[tokio::test]
    async fn a_clean_fold_whose_session_turns_dirty_while_it_diffs_waits_for_its_read_to_hold() {
        let fx = fixture(&[("a.md", "a\nb\nc\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, run| {
            if run == 0 {
                session.apply_replace("peer", "A\nb\nc\n").unwrap();
            }
        });
        on_off_lock_diff(ha.session(), probe);

        fx.external_write("a.md", "a\nb\nC\n");
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "A\nb\nc\n",
            "a read that has not held merged into dirty text"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty());
            assert!(
                matches!(
                    st.session_state.content_observation(),
                    Some((hash, _, _)) if hash == content_hash("a\nb\nC\n")
                ),
                "the read is not recorded to be corroborated"
            );
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "only the peer's update: {frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "peer");

        backdate_pending_fold(ha.session());
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "A\nb\nC\n");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(frames[0]["updates"][0]["changes"], json!([4, [2, "C", ""]]));
    }

    /// A fold of a read that has held, into a dirty session, that loses the
    /// race on every attempt off the lock is computed under it, within the
    /// budget the lock allows, and still merges.
    #[tokio::test]
    async fn a_disk_fold_that_keeps_losing_the_race_folds_under_the_lock() {
        let fx = fixture(&[("a.md", "a\nb\nc\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "a\nB\nc\n").unwrap();
        fx.external_write("a.md", "a\nb\nC\n");
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, run| {
            let top = "p\n".repeat(run + 1);
            session
                .apply_replace("peer", &format!("{top}a\nB\nc\n"))
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        tokio::time::timeout(
            Duration::from_secs(30),
            reconcile_session(ha.session(), &fx.workspace),
        )
        .await
        .expect("the fold settles");
        assert_eq!(runs.load(Ordering::SeqCst), OFF_LOCK_ATTEMPTS);
        let top = "p\n".repeat(OFF_LOCK_ATTEMPTS);
        assert_eq!(ha.session().authority_view().0, format!("{top}a\nB\nC\n"));
        let frames = drain(&mut rx);
        let last = frames.last().expect("frames");
        assert_eq!(last["updates"][0]["clientID"], "$disk");
        assert_eq!(
            last["updates"][0]["changes"],
            json!([2 * OFF_LOCK_ATTEMPTS + 4, [2, "C", ""]])
        );
    }

    /// A dirty fold that loses the race on every attempt off the lock still
    /// merges edits that do not overlap: the merge under the lock runs within
    /// the budget off it, paid once. Its 40,000 lines a text are past the
    /// budget a diff under the lock gets.
    #[tokio::test]
    async fn a_dirty_fold_that_keeps_losing_the_race_still_merges() {
        let ancestor: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
        let fx = fixture(&[("a.md", ancestor.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let local = ancestor.replacen("line 1\n", "line one\n", 1);
        ha.session().apply_replace("c1", &local).unwrap();
        drain(&mut rx);
        let raced = local.clone();
        let (runs, probe) = counting_probe(move |session, run| {
            let top = "p\n".repeat(run + 1);
            session
                .apply_replace("peer", &format!("{top}{raced}"))
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        let disk = ancestor.replacen("line 39998\n", "line 39998 disk\n", 1);
        fx.external_write("a.md", &disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            ha.session().merge_disk_now(disk, &stat, true, true),
        )
        .await
        .expect("the fold settles");
        assert_eq!(runs.load(Ordering::SeqCst), OFF_LOCK_ATTEMPTS);
        let top = "p\n".repeat(OFF_LOCK_ATTEMPTS);
        let merged = format!(
            "{top}{}",
            local.replacen("line 39998\n", "line 39998 disk\n", 1)
        );
        {
            let st = ha.session().lock_state();
            assert!(
                !matches!(st.session_state, SessionState::Conflicted(_)),
                "edits that do not overlap became a conflict"
            );
            assert!(st.text == merged, "the authority is not the merge");
        }
        let frames = drain(&mut rx);
        let last = frames.last().expect("frames");
        assert_eq!(last["updates"][0]["clientID"], "$disk");
        let before = merged.find("line 39998 disk\n").unwrap();
        assert_eq!(
            last["updates"][0]["changes"],
            json!([before, [11, "line 39998 disk", ""], 11])
        );
    }

    /// A dirty fold merged under the lock after losing every race off it
    /// diffs its update within the budget under the lock: the disk changed
    /// every other line of 3,000, which merges within the budget off the
    /// lock but is past the one under it, so the update is one span over the
    /// changed lines.
    #[tokio::test]
    async fn a_dirty_fold_that_keeps_losing_the_race_diffs_its_update_under_the_lock() {
        let ancestor: String = (0..3000).map(|i| format!("line {i}\n")).collect();
        let fx = fixture(&[("a.md", ancestor.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let local = ancestor.replacen("line 1\n", "line one\n", 1);
        ha.session().apply_replace("c1", &local).unwrap();
        drain(&mut rx);
        let raced = local.clone();
        let (runs, probe) = counting_probe(move |session, run| {
            let top = "p\n".repeat(run + 1);
            session
                .apply_replace("peer", &format!("{top}{raced}"))
                .unwrap();
        });
        on_off_lock_diff(ha.session(), probe);

        let disk_line = |i: usize, line: &str| {
            if i >= 4 && i.is_multiple_of(2) {
                format!("LINE {i}\n")
            } else {
                line.to_owned()
            }
        };
        let disk: String = (0..3000)
            .map(|i| disk_line(i, &format!("line {i}\n")))
            .collect();
        fx.external_write("a.md", &disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            ha.session().merge_disk_now(disk, &stat, true, true),
        )
        .await
        .expect("the fold settles");
        assert_eq!(runs.load(Ordering::SeqCst), OFF_LOCK_ATTEMPTS);
        let top = "p\n".repeat(OFF_LOCK_ATTEMPTS);
        let authority = format!("{top}{local}");
        let merged: String = top.clone()
            + &local
                .split_inclusive('\n')
                .enumerate()
                .map(|(i, line)| disk_line(i, line))
                .collect::<String>();
        {
            let st = ha.session().lock_state();
            assert!(
                !matches!(st.session_state, SessionState::Conflicted(_)),
                "edits that do not overlap became a conflict"
            );
            assert!(st.text == merged, "the authority is not the merge");
        }
        let frames = drain(&mut rx);
        let last = frames.last().expect("frames");
        assert_eq!(last["updates"][0]["clientID"], "$disk");
        let head = merged.find("LINE 4\n").unwrap();
        let tail = "line 2999\n".len();
        assert_eq!(
            last["updates"][0]["changes"],
            serde_json::to_value(one_span_of_lines(&authority, &merged, head, tail)).unwrap()
        );
    }

    /// A reload whose authority moves while it diffs diffs again, so the
    /// update it logs turns the text the session then holds into the disk's.
    #[tokio::test]
    async fn a_reload_diffs_again_when_the_authority_moves_while_it_diffs() {
        let fx = fixture(&[("a.md", "a\nb\nc\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        let (runs, probe) = counting_probe(|session, run| {
            if run == 0 {
                session.apply_replace("peer", "a\nb\nc\nd\n").unwrap();
            }
        });
        on_off_lock_diff(ha.session(), probe);

        fx.external_write("a.md", "a\nB\nc\n");
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(ha.session().authority_view().0, "a\nB\nc\n");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let frames = drain(&mut rx);
        assert_eq!(frames[0]["updates"][0]["clientID"], "peer");
        assert_eq!(frames[1]["version"], 1);
        assert_eq!(frames[1]["updates"][0]["clientID"], "$disk");
        assert_eq!(
            frames[1]["updates"][0]["changes"],
            json!([2, [2, "B", ""], 2, [2]])
        );
    }

    #[tokio::test]
    async fn an_http_replacement_of_a_2_mib_document_logs_its_line_hunks() {
        // Just under 2 MiB: 49,900 lines of 42 bytes, every sixteenth of the
        // first 48,000 changed.
        let line = |i: usize, changed: bool| {
            let word = ["alpha", "beta ", "gamma", "delta"][i % 4];
            let head = if changed { "LINE" } else { "line" };
            format!("{head} {i:05} {word} {:>24}\n", i * 7919 % 100_003)
        };
        let old: String = (0..49_900).map(|i| line(i, false)).collect();
        let new: String = (0..49_900)
            .map(|i| line(i, i < 48_000 && i % 16 == 3))
            .collect();
        let fx = fixture(&[("a.md", old.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);

        // The step of a 2 MiB text can outlast a push's deadline in a test
        // build; the log of its hunks is what this reads.
        let outcome = ha
            .session()
            .apply_http_replace(
                &fx.workspace,
                "$http",
                &new,
                current_preconditions(ha.session()),
                &Freezes::default(),
                Instant::now() + Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        assert_eq!(ha.session().authority_view().0, new);
        let frames = drain(&mut rx);
        let sections = frames[0]["updates"][0]["changes"]
            .as_array()
            .expect("a change set");
        let edits = sections.iter().filter(|section| section.is_array()).count();
        assert_eq!(edits, 3000);
    }

    /// `count` changed lines of 356 characters, each followed by a blank
    /// line. As line hunks each costs 380 bytes of the log, as one span 364.
    fn log_sized_pair(count: usize) -> (String, String) {
        let line = |i: usize, fill: &str| format!("{i:04}{}\n\n", fill.repeat(352));
        let old: String = (0..count).map(|i| line(i, "a")).collect();
        let new: String = (0..count).map(|i| line(i, "b")).collect();
        (old, new)
    }

    /// The log keeps a replacement's update when its line hunks alone would
    /// cost more than the log holds, so a client one version behind still
    /// catches up from the log.
    #[tokio::test]
    async fn a_replacement_whose_hunks_would_overflow_the_log_keeps_its_update() {
        let (old, new) = log_sized_pair(720);
        let fx = fixture(&[("a.md", old.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);

        let outcome = ha
            .session()
            .apply_http_replace(
                &fx.workspace,
                "$http",
                &new,
                current_preconditions(ha.session()),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, HttpReplaceOutcome::Applied { .. }));
        let st = ha.session().lock_state();
        assert_eq!(
            (st.log_base, st.log.len()),
            (0, 1),
            "the update evicted itself from the log"
        );
        assert_eq!(st.log[0].changes, one_span_of_lines(&old, &new, 0, 1));
    }

    /// `old -> new` as one replaced span over everything between their first
    /// `head` bytes and last `tail` bytes, which the caller built as whole
    /// lines alike in both texts.
    fn one_span_of_lines(old: &str, new: &str, head: usize, tail: usize) -> ChangeSetJson {
        let mut sections = Vec::new();
        if head > 0 {
            sections.push(Section::Retain(changes::utf16_len(&old[..head])));
        }
        let lines = &new[head..new.len() - tail];
        sections.push(Section::Edit {
            del: changes::utf16_len(&old[head..old.len() - tail]),
            lines: if lines.is_empty() {
                Vec::new()
            } else {
                lines.split('\n').map(str::to_owned).collect()
            },
        });
        if tail > 0 {
            sections.push(Section::Retain(changes::utf16_len(
                &old[old.len() - tail..],
            )));
        }
        ChangeSetJson { sections }
    }

    #[test]
    fn synthetic_changes_are_one_span_where_the_hunks_would_overflow_the_log() {
        let author = "$http";
        let (old, new) = log_sized_pair(689);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        assert!(changeset_cost(&hunks) + author.len() <= DOC_LOG_MAX_BYTES);
        assert_eq!(
            synthetic_changes(&old, &new, author, DiffBudget::OffLock),
            hunks
        );

        // Only the closing blank line is alike at either end.
        let (old, new) = log_sized_pair(690);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        let span = one_span_of_lines(&old, &new, 0, 1);
        assert!(changeset_cost(&hunks) + author.len() > DOC_LOG_MAX_BYTES);
        assert!(changeset_cost(&span) + author.len() <= DOC_LOG_MAX_BYTES);
        assert_eq!(
            synthetic_changes(&old, &new, author, DiffBudget::OffLock),
            span
        );
    }

    /// Past the diff's budget the update is one span over the changed lines,
    /// whole: a line the writer edited in place and 9,000 lines it added
    /// after it, which put the edit distance past what the pass measures.
    #[test]
    fn synthetic_changes_are_one_span_of_whole_lines_past_the_budget() {
        let added: String = (0..9000).map(|i| format!("n{i}\n")).collect();
        let old = "keep\nthe quick fox\nend\n";
        let new = format!("keep\nthe quick brown fox\n{added}end\n");
        assert_eq!(
            changes::line_hunk_diff(old, &new, DiffBudget::OffLock),
            None
        );
        assert_eq!(
            synthetic_changes(old, &new, DISK_CLIENT, DiffBudget::OffLock),
            one_span_of_lines(old, &new, 5, 4)
        );
    }

    /// `count` one-character lines deleted, each before a kept line of
    /// `kept` characters.
    fn deletions_between(count: usize, kept: usize) -> (String, String) {
        let keep = format!("{}\n", "k".repeat(kept));
        let old: String = (0..count).map(|_| format!("d\n{keep}")).collect();
        (old, keep.repeat(count))
    }

    #[test]
    fn synthetic_changes_are_one_span_past_twice_its_cost() {
        // As hunks each deletion costs 16 bytes with the retain after it;
        // the one span over the changed lines, all but the last kept line,
        // inserts each of those kept lines instead, at 4 bytes more than its
        // length. With 4-character lines the hunks cost just under twice the
        // span, with 3-character lines just over.
        let (old, new) = deletions_between(100, 4);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        let span = one_span_of_lines(&old, &new, 0, 5);
        assert_eq!((changeset_cost(&hunks), changeset_cost(&span)), (1600, 812));
        assert_eq!(
            synthetic_changes(&old, &new, DISK_CLIENT, DiffBudget::OffLock),
            hunks
        );

        let (old, new) = deletions_between(100, 3);
        let hunks = changes::line_hunk_diff(&old, &new, DiffBudget::OffLock).unwrap();
        let span = one_span_of_lines(&old, &new, 0, 4);
        assert_eq!((changeset_cost(&hunks), changeset_cost(&span)), (1600, 713));
        assert_eq!(
            synthetic_changes(&old, &new, DISK_CLIENT, DiffBudget::OffLock),
            span
        );
    }

    /// 140,000 short lines, an edit to the first on one side and a line
    /// added at the end on the other: they merge, but the texts hold more
    /// lines than a diff's budget.
    fn merge_past_the_budget() -> (String, String, String) {
        let ancestor: String = (0..140_000).map(|i| format!("{i}\n")).collect();
        let authority = ancestor.replacen("0\n", "zero\n", 1);
        let disk = format!("{ancestor}140000\n");
        (ancestor, authority, disk)
    }

    #[test]
    fn merge_text_snapshots_reports_a_conflict_past_the_diff_budget() {
        let (ancestor, authority, disk) = merge_past_the_budget();
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            None
        );
        assert_eq!(
            merge_text_snapshots("0\n1\n", "zero\n1\n", "0\n1\n2\n", DiffBudget::OffLock),
            Some("zero\n1\n2\n".into())
        );

        // One line of 6,000 distinct characters, a third of the first half
        // rewritten on one side and a third of the second half on the other:
        // the line pass conflicts and the scalar pass merges off the lock,
        // but its diffs are past the budget under it.
        let ancestor_char = |i: usize| char::from_u32(0x4e00 + i as u32).unwrap();
        let line = |a: bool, d: bool| -> String {
            (0..6000)
                .map(|i| match (i % 3 == 0, i < 3000) {
                    (true, true) if a => 'a',
                    (true, false) if d => 'd',
                    _ => ancestor_char(i),
                })
                .chain(['\n'])
                .collect()
        };
        let (ancestor, authority, disk) =
            (line(false, false), line(true, false), line(false, true));
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            Some(line(true, true))
        );
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::UnderLock),
            None
        );
    }

    /// The scalar pass is held to the budget's item count: one line of
    /// 85,000 scalars, its first rewritten on one side and its last on the
    /// other, merges off the lock, but each of its scalar diffs reads 170,000
    /// scalars, past what a diff under the lock may.
    #[test]
    fn merge_text_snapshots_holds_the_scalar_pass_to_the_budget() {
        let scalars: Vec<char> = (0..85_000)
            .map(|i| char::from_u32(0x4e00 + i % 20_000).unwrap())
            .collect();
        let text = |first: Option<char>, last: Option<char>| -> String {
            let mut text = scalars.clone();
            if let Some(first) = first {
                text[0] = first;
            }
            if let Some(last) = last {
                text[84_999] = last;
            }
            text.into_iter().collect()
        };
        let (ancestor, authority, disk) = (
            text(None, None),
            text(Some('A'), None),
            text(None, Some('D')),
        );
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            Some(text(Some('A'), Some('D')))
        );
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::UnderLock),
            None
        );
    }

    /// A dirty merge past the budget is the conflict: both texts are kept
    /// and the user is asked.
    #[tokio::test]
    async fn a_dirty_merge_past_the_diff_budget_enters_the_conflict() {
        let (ancestor, local, disk) = merge_past_the_budget();
        let fx = fixture(&[("a.md", ancestor.as_str())]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", &local).unwrap();
        drain(&mut rx);

        fx.external_write("a.md", &disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.clone(), &stat, true, true)
            .await;
        let st = ha.session().lock_state();
        let SessionState::Conflicted(conflict) = &st.session_state else {
            panic!("a merge past the budget must ask, not merge");
        };
        assert!(st.text == local, "the authority is not kept");
        assert!(
            conflict.disk_version == content_hash(&disk),
            "the disk text is not kept"
        );
    }

    #[tokio::test]
    async fn nonoverlapping_external_edit_merges_flushes_and_broadcasts_once() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session()
            .apply_replace("c1", "alpha local\nbeta\ngamma\n")
            .unwrap();
        drain(&mut rx);

        std::fs::write(fx.root.path().join("a.md"), "alpha\nbeta\ngamma disk\n").unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        let merged = "alpha local\nbeta\ngamma disk\n";
        assert_eq!(ha.session().authority_view().0, merged);
        let updates = drain(&mut rx);
        assert_eq!(updates.len(), 1, "merged authority broadcasts once");
        assert_eq!(updates[0]["type"], "updates");
        assert_eq!(updates[0]["updates"][0]["clientID"], "$disk");
        // The merged line is replaced whole and the lines above it kept.
        assert_eq!(
            updates[0]["updates"][0]["changes"],
            json!([17, [6, "gamma disk", ""]])
        );

        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), merged);
        let flushed = drain(&mut rx);
        assert_eq!(flushed.len(), 1, "merged authority flushes once");
        assert_eq!(flushed[0]["type"], "flush");
        assert_eq!(flushed[0]["dirty"], false);
    }

    #[tokio::test]
    async fn same_line_nonoverlapping_external_edit_merges_without_conflict() {
        let baseline = "MAT-C-V1-123\n";
        let local = "MAT-C-TYPED-123 MAT-C-V1-123\n";
        let disk = "MAT-C-V2-123\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", local).unwrap();
        drain(&mut rx);

        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;

        assert_eq!(
            ha.session().authority_view().0,
            "MAT-C-TYPED-123 MAT-C-V2-123\n"
        );
        let updates = drain(&mut rx);
        assert_eq!(updates.len(), 1, "the merged disk edit broadcasts once");
        assert_eq!(updates[0]["type"], "updates");
        assert_eq!(updates[0]["updates"][0]["clientID"], "$disk");
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Dirty { .. }
        ));
    }

    #[test]
    fn scalar_merge_preserves_unicode_and_rejects_true_overlap() {
        assert_eq!(
            merge_text_snapshots(
                "🙂 café\n",
                "note 🙂 café\n",
                "🙂 cafe\u{301}\n",
                DiffBudget::OffLock
            ),
            Some("note 🙂 cafe\u{301}\n".into())
        );
        assert_eq!(
            merge_text_snapshots(
                "same value\n",
                "same local\n",
                "same disk\n",
                DiffBudget::OffLock
            ),
            None
        );
    }

    #[test]
    fn scalar_merge_bounds_only_the_changed_span() {
        let shared = "x".repeat(300_000);
        let ancestor = format!("{shared}abc\n");
        let authority = format!("{shared}aXbc\n");
        let disk = format!("{shared}abYc\n");
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            Some(format!("{shared}aXbYc\n"))
        );

        let ancestor = "a".repeat(90_000);
        let authority = "b".repeat(90_000);
        let disk = "c".repeat(90_000);
        assert_eq!(
            merge_text_snapshots(&ancestor, &authority, &disk, DiffBudget::OffLock),
            None,
            "a huge divergent scalar span must stay a bounded conflict"
        );
    }

    #[tokio::test]
    async fn overlapping_external_edit_conflicts_and_reload_adopts_disk() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", local).unwrap();
        drain(&mut rx);

        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("overlapping edits must conflict");
            };
            assert_eq!(st.baseline.content, baseline);
            assert_eq!(st.text, local);
            assert_eq!(conflict.baseline_version, content_hash(baseline));
            assert_eq!(conflict.disk_version, content_hash(disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_version, content_hash(disk));
        }
        // No silent winner, but a loud announcement: every attachment
        // hears the conflict the moment it latches.
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);

        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(ha.session().authority_view().0, disk);
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Clean
        ));
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(frames[1]["type"], "conflict");
        assert_eq!(frames[1]["active"], false);
        assert_eq!(frames[2]["type"], "flush");
        assert_eq!(frames[2]["dirty"], false);
        assert_eq!(frames[2]["size"], disk.len() as u64);
    }

    /// Enter a retained conflict deterministically: local edit, then a
    /// divergent same-line disk write folded through merge_disk.
    async fn force_overlap_conflict(fx: &Fixture, ha: &DocAttachHandle, local: &str, disk: &str) {
        ha.session().apply_replace("c1", local).unwrap();
        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Conflicted(_)
        ));
    }

    #[tokio::test]
    async fn conflicted_reconcile_keeps_the_retained_disk_side_fresh() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk_one = "alpha disk\nbeta\n";
        let disk_two = "alpha disk two\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk_one).await;
        drain(&mut rx);

        // The disk moves again while conflicted. The retained side corroborates
        // and refreshes; authority and baseline stay frozen.
        fx.external_write("a.md", disk_two);
        reconcile_session(ha.session(), &fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("still conflicted while parked");
            };
            assert_eq!(
                conflict.disk_version,
                content_hash(disk_one),
                "an uncorroborated observation must not swap the retained side"
            );
        }
        backdate_conflict_observation(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("still divergent, still conflicted");
            };
            assert_eq!(conflict.disk_version, content_hash(disk_two));
            assert_eq!(st.text, local);
            assert_eq!(st.baseline.content, baseline);
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1, "the refreshed retained side re-announces");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
    }

    #[tokio::test]
    async fn conflicted_session_collapses_when_disk_converges_on_authority() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // The external writer converges on the live authority: the
        // divergence is gone and the conflict must evaporate.
        fx.external_write("a.md", local);
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_conflict_observation(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            assert!(matches!(st.session_state, SessionState::Clean));
            assert_eq!(st.text, local);
            assert_eq!(st.baseline.content, local);
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], false);
        assert_eq!(frames[1]["type"], "flush");
        assert_eq!(frames[1]["dirty"], false);
    }

    #[tokio::test]
    async fn reload_from_disk_adopts_live_disk_over_the_retained_capture() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk_one = "alpha disk\nbeta\n";
        let disk_two = "alpha disk two\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk_one).await;
        drain(&mut rx);

        // A further external write the reconciler has NOT seen (no
        // event, no corroboration): resolve must still adopt the live
        // bytes, never the retained capture.
        fx.external_write("a.md", disk_two);
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(ha.session().authority_view().0, disk_two);
        {
            let st = ha.session().lock_state();
            assert!(matches!(st.session_state, SessionState::Clean));
            assert_eq!(st.baseline.content, disk_two);
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        // The changed line is replaced whole and the line below it kept.
        assert_eq!(
            frames[0]["updates"][0]["changes"],
            json!([[12, "alpha disk two", ""], 5])
        );
        assert_eq!(frames[1]["type"], "conflict");
        assert_eq!(frames[1]["active"], false);
        assert_eq!(frames[2]["type"], "flush");
    }

    #[tokio::test]
    async fn incremental_reattach_restates_the_conflict() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);
        let version = ha.session().lock_state().version;

        // A reconnect with a usable version (socket blip across the
        // conflict entry) must still learn about the conflict: the
        // transition bumped no version, so the catch-up would
        // otherwise be silent.
        let (_hb, mut rx2) = resume(&fx, "a.md", "w2", version).await;
        let frames = drain(&mut rx2);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(frames[0]["updates"], json!([]));
        assert_eq!(frames[1]["active"], true);
    }

    #[tokio::test]
    async fn same_bytes_rewrite_refreshes_the_retained_token() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // The external tool re-saves identical bytes: only the mtime
        // moves. The retained side must adopt the fresh token or the
        // first "Keep mine" CAS-writes against a dead one and 409s.
        fx.external_write("a.md", disk);
        let restamped = fx.workspace.stat("a.md").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("same-bytes rewrite must not resolve the conflict");
            };
            assert_eq!(conflict.disk_mtime_ns, restamped.mtime_ns);
        }
        assert_eq!(
            ha.session()
                .overwrite_conflict(
                    &fx.workspace,
                    &fx.self_writes,
                    &Freezes::default(),
                    &ChosenOver::UNNAMED
                )
                .await,
            Resolution::Resolved,
            "keep-mine must land on the first click"
        );
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), local);
    }

    #[tokio::test]
    async fn external_delete_while_conflicted_refreshes_to_the_removal_marker() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // The file vanishes while conflicted: after corroboration the
        // retained side must become the removal marker instead of
        // offering a ghost disk side forever.
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("uncorroborated absence keeps the conflict");
            };
            assert_eq!(
                conflict.disk_version,
                content_hash(disk),
                "retained side not yet swapped"
            );
        }
        backdate_conflict_observation(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("delete versus edit stays a retained conflict");
            };
            assert_eq!(conflict.disk_version, content_hash(REMOVED_DISK_MARKER));
            assert_eq!(st.text, local, "authority untouched");
        }
    }

    #[tokio::test]
    async fn conflicted_snapshot_marks_the_conflict_for_fresh_attaches() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        force_overlap_conflict(&fx, &ha, local, disk).await;
        drain(&mut rx);

        // "Close and reopen the tab": the fresh attach still serves the
        // authority text, but the snapshot now says so out loud.
        let (_hb, mut rx2) = attach(&fx, "a.md", "w2", None).await;
        let frames = drain(&mut rx2);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["doc"], local);
        assert_eq!(frames[0]["conflicted"], true);
        assert_eq!(frames[0]["dirty"], true);
    }

    #[tokio::test]
    async fn overwrite_conflict_flushes_authority_and_rebroadcasts() {
        let baseline = "alpha\nbeta\n";
        let local = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", local).unwrap();
        drain(&mut rx);
        fx.external_write("a.md", disk);
        let stat = fx.workspace.stat("a.md").unwrap();
        ha.session()
            .merge_disk_now(disk.to_string(), &stat, true, true)
            .await;
        drain(&mut rx); // the conflict announcement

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
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), local);
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], false);
        assert_eq!(frames[1]["type"], "flush");
        assert_eq!(frames[2]["type"], "snapshot");
        assert_eq!(frames[2]["doc"], local);
    }

    #[tokio::test]
    async fn conflicted_session_rehydrates_after_server_restart_without_flushing_authority() {
        let baseline = "alpha\nbeta\n";
        let authority = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", authority)
            .expect("local edit");
        drain(&mut frames);

        fx.external_write("a.md", disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("restart attach");
        let view = reopened.session().http_read_view();
        assert_eq!(view.content, authority, "live authority rehydrates");
        assert!(view.disk_conflicted, "conflict state survives restart");
        {
            let state = reopened.session().lock_state();
            assert_eq!(state.baseline.content, baseline);
            assert_eq!(state.baseline.content_hash, content_hash(baseline));
            let SessionState::Conflicted(conflict) = &state.session_state else {
                panic!("reopened document must remain conflicted");
            };
            assert_eq!(conflict.baseline_version, state.baseline.content_hash);
            assert_eq!(conflict.authority_version, state.version);
        }

        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            disk,
            "restart must not flush stale authority over retained disk"
        );
    }

    #[tokio::test]
    async fn conflicted_rehydration_collapses_when_disk_already_matches_authority() {
        let baseline = "alpha\nbeta\n";
        let authority = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", authority)
            .expect("local edit");
        drain(&mut frames);

        fx.external_write("a.md", disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        fx.external_write("a.md", authority);
        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("restart attach");
        assert!(
            !reopened.session().http_read_view().disk_conflicted,
            "a resolved conflict must not re-prompt"
        );
        {
            let state = reopened.session().lock_state();
            assert!(matches!(state.session_state, SessionState::Clean));
            assert_eq!(state.text, authority);
            assert_eq!(state.baseline.content, authority);
        }

        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), authority);
    }

    #[tokio::test]
    async fn conflicted_rehydration_collapses_to_dirty_when_disk_matches_baseline() {
        let baseline = "alpha\nbeta\n";
        let authority = "alpha local\nbeta\n";
        let disk = "alpha disk\nbeta\n";
        let fx = fixture(&[("a.md", baseline)]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", authority)
            .expect("local edit");
        drain(&mut frames);

        fx.external_write("a.md", disk);
        handle.session().lock_state().flushed_mtime_ns = None;
        reconcile_session(handle.session(), &fx.workspace).await;
        backdate_pending_fold(handle.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(handle.session().http_read_view().disk_conflicted);
        drop(handle);

        fx.external_write("a.md", baseline);
        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("restart attach");
        assert!(
            !reopened.session().http_read_view().disk_conflicted,
            "a baseline-restored conflict must not re-prompt"
        );
        {
            let state = reopened.session().lock_state();
            assert!(matches!(state.session_state, SessionState::Dirty { .. }));
            assert_eq!(state.text, authority);
            assert_eq!(state.baseline.content, baseline);
        }

        backdate_dirty(reopened.session());
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), authority);
    }

    #[tokio::test]
    async fn delete_while_dirty_enters_conflicted() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        ha.session().apply_replace("c1", "local").unwrap();
        drain(&mut rx);

        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("delete versus edit must enter Conflicted");
            };
            assert_eq!(st.text, "local");
            assert_eq!(st.baseline.content, "base");
            assert_eq!(conflict.baseline_version, content_hash("base"));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_mtime_ns, None);
        }
        let frames = drain(&mut rx);
        assert_eq!(
            frames.len(),
            1,
            "neither side wins, but the conflict is announced"
        );
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
        drop(ha);

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("removed-side conflict rehydrates");
        let view = reopened.session().http_read_view();
        assert_eq!(view.content, "local");
        assert!(view.disk_conflicted);
        {
            let st = reopened.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("removed-side conflict must survive restart");
            };
            assert_eq!(conflict.disk_version, content_hash(REMOVED_DISK_MARKER));
        }
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(!fx.root.path().join("a.md").exists());
    }

    #[tokio::test]
    async fn unreadable_external_replacement_enters_conflicted() {
        let fx = fixture(&[("a.md", "authority")]);
        let (ha, mut rx) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rx);
        std::fs::write(fx.root.path().join("a.md"), [0xff, 0xfe]).unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;

        reconcile_session(ha.session(), &fx.workspace).await;

        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("unreadable replacement must conflict");
            };
            assert_eq!(st.text, "authority");
            assert_eq!(st.baseline.content, "authority");
            assert_ne!(conflict.disk_version, content_hash(""));
        }
        let frames = drain(&mut rx);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
        drop(ha);

        let restarted = Arc::new(DocRegistry::new());
        let reopened = restarted
            .attach(&fx.workspace, "a.md", "w2", None)
            .await
            .expect("unreadable-side conflict rehydrates");
        let view = reopened.session().http_read_view();
        assert_eq!(view.content, "authority");
        assert!(view.disk_conflicted);
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            std::fs::read(fx.root.path().join("a.md")).unwrap(),
            [0xff, 0xfe]
        );
    }

    #[tokio::test]
    async fn concurrent_first_attaches_share_one_session() {
        let fx = fixture(&[("a.md", "x")]);
        let (a, b) = tokio::join!(
            fx.registry.attach(&fx.workspace, "a.md", "w1", None),
            fx.registry.attach(&fx.workspace, "a.md", "w2", None),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(a.session(), b.session()));
        assert_eq!(fx.registry.lock_sessions().len(), 1);
        assert_eq!(a.session().attach_count(), 2);
    }

    #[tokio::test]
    async fn push_commits_fans_to_all_and_acks_sender() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([1, [0, "X"], 1]))],
        )
        .await
        .unwrap();

        let a_frames = drain(&mut rxa);
        assert_eq!(a_frames.len(), 2, "sender sees echo then ack: {a_frames:?}");
        assert_eq!(a_frames[0]["type"], "updates");
        assert_eq!(a_frames[0]["version"], 0);
        assert_eq!(a_frames[0]["updates"][0]["clientID"], "c1");
        assert_eq!(
            a_frames[0]["updates"][0]["changes"],
            json!([1, [0, "X"], 1])
        );
        assert_eq!(a_frames[1]["type"], "push-ok");
        assert_eq!(a_frames[1]["version"], 1);

        let b_frames = drain(&mut rxb);
        assert_eq!(b_frames.len(), 1);
        assert_eq!(b_frames[0]["type"], "updates");

        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "aXb");
    }

    /// A push is in the editor-session store when it is answered, with no
    /// flusher tick: the first as the record of its head, the next as a batch
    /// in the journal beside that record.
    #[tokio::test]
    async fn a_push_is_recorded_before_its_answer_and_the_next_lands_in_the_journal() {
        let fx = fixture(&[("a.md", "base")]);
        let sidecar = sidecar_record(&fx, "a.md");
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let record =
            || -> Value { serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap() };

        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        let first = record();
        handle
            .push(
                Ok(&fx.workspace),
                1,
                None,
                vec![update("c1", json!([5, [0, "y"]]))],
            )
            .await
            .unwrap();
        let second = record();
        let journal = std::fs::read(pair_load::journal_file(&fx, "a.md")).unwrap_or_default();
        let (_loaded, served) = served(&crashed_copy(&fx), "a.md").await;
        assert_eq!(
            (
                (
                    first["authority"].clone(),
                    first["authority_version"].clone()
                ),
                second == first,
                journal.windows(3).any(|bytes| bytes == b"\"y\""),
                served
            ),
            ((json!("basex"), json!(1)), true, true, json!("basexy")),
            "(the record after the first push, the same record after the second, the \
             journal holds the second's batch, a copy's text)"
        );
    }

    /// A push after a record write is a delta in the journal beside that
    /// record, and a committed delta leaves the pair current with nothing
    /// owed, so the session's record is not due.
    #[tokio::test]
    async fn a_delta_after_a_record_write_lands_in_the_journal_and_leaves_nothing_due() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        handle.session().persist_recovery(&fx.workspace).await;
        handle
            .push(
                Ok(&fx.workspace),
                1,
                None,
                vec![update("c1", json!([5, [0, "y"]]))],
            )
            .await
            .unwrap();
        let session = handle.session();
        assert_eq!(
            (
                session.lock_state().recovery_pending,
                record_slot::seen(session),
                pair_load::journal_file(&fx, "a.md").exists()
            ),
            (
                false,
                record_slot::slot_line("recorded", "own", Some(2), false, false, false),
                true
            ),
            "(the record due, the slot, a journal at its name)"
        );
    }

    #[tokio::test]
    async fn stale_push_answers_push_stale_to_sender_only() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[2, "yo"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);
        drain(&mut rxb);

        // B pushes at the version it last confirmed; the authority has
        // moved on.
        hb.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c2", json!([2, [0, "!"]]))],
        )
        .await
        .unwrap();
        let b_frames = drain(&mut rxb);
        assert_eq!(b_frames.len(), 1);
        assert_eq!(b_frames[0]["type"], "push-stale");
        assert_eq!(b_frames[0]["version"], 1);
        assert_eq!(drain(&mut rxa).len(), 0, "no fan on a stale push");

        // After rebasing (here: recomputing against v1) the push lands.
        hb.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c2", json!([2, [0, "!"]]))],
        )
        .await
        .unwrap();
        assert_eq!(hb.session().authority_view().0, "yo!");
    }

    /// Take frames from `rx` up to and including the first of type
    /// `answer`, counting each in `taken`, and return the count at that
    /// frame: its position in the attachment's outbox.
    fn taken_through(
        rx: &mut mpsc::UnboundedReceiver<String>,
        taken: &mut u64,
        answer: &str,
    ) -> u64 {
        loop {
            let frame = rx.try_recv().expect("the answer is queued");
            *taken += 1;
            let frame: Value = serde_json::from_str(&frame).expect("frames are JSON");
            if frame["type"] == answer {
                return *taken;
            }
        }
    }

    /// A push answers the position of its answer in its attachment's outbox:
    /// the number of frames the attachment's receiver has taken when it takes
    /// that `push-ok` or `push-stale`, the frames of its registration
    /// included. A frame another attachment fans to it between two of its
    /// own pushes moves the next position by one.
    #[tokio::test]
    async fn a_push_answers_the_position_of_its_answer_in_the_outbox() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let mut taken_a = 0;
        let first = ha
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([2, [0, "c"]]))],
            )
            .await
            .unwrap();
        assert_eq!(first, taken_through(&mut rxa, &mut taken_a, "push-ok"));

        // A resume registers with several frames, the peer's cursor among
        // them.
        ha.cursor(1, 1);
        let (hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let mut taken_b = 0;
        let stale = hb
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c2", json!([3, [0, "!"]]))],
            )
            .await
            .unwrap();
        assert_eq!(stale, taken_through(&mut rxb, &mut taken_b, "push-stale"));

        // The peer's push fans its updates to this attachment between two of
        // its own pushes.
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([3, [0, "d"]]))],
        )
        .await
        .unwrap();
        let again = hb
            .push(
                Ok(&fx.workspace),
                1,
                None,
                vec![update("c2", json!([3, [0, "!"]]))],
            )
            .await
            .unwrap();
        assert_eq!(again, taken_through(&mut rxb, &mut taken_b, "push-stale"));
        assert_eq!(
            again,
            stale + 2,
            "the peer's updates and the second push-stale"
        );

        // A peer's cursor is counted as well, and so is a push's own fan.
        ha.cursor(2, 2);
        let taken = hb
            .push(
                Ok(&fx.workspace),
                2,
                None,
                vec![update("c2", json!([4, [0, "!"]]))],
            )
            .await
            .unwrap();
        assert_eq!(taken, taken_through(&mut rxb, &mut taken_b, "push-ok"));
        assert_eq!(hb.session().authority_view().0, "abcd!");
    }

    #[tokio::test]
    async fn push_batch_is_all_or_nothing_and_rejects_bad_input() {
        let fx = fixture(&[("a.md", "abc")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Second update's span mismatches the doc the first produces.
        let err = ha
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([[3, "xy"]])), update("c1", json!([99]))],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PushError::Apply(ApplyError::LengthMismatch { .. })
        ));
        {
            let st = ha.session().lock_state();
            assert_eq!(st.text, "abc", "failed batch must not touch the authority");
            assert_eq!(st.version, 0);
        }
        assert_eq!(drain(&mut rxa).len(), 0, "failed batch fans nothing");

        // Reserved synthetic ids are rejected before anything runs.
        let err = ha
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("$disk", json!([3]))],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::ReservedClientId(_)));
    }

    /// A batch of whole-document retains changes nothing, yet each update
    /// takes its version and its log entry and is fanned, and the fold neither
    /// reads nor copies the text.
    #[tokio::test]
    async fn a_push_of_whole_retains_over_2_mib_logs_and_fans_each_without_a_pass() {
        // Just under 2 MiB of one-, two-, three- and four-byte chars.
        let text = "ab\u{e9}\u{6f22}\u{1f600}\n".repeat(TEXT_WRITE_LIMIT as usize / 12);
        let fx = fixture(&[("a.md", text.as_str())]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);
        let len16 = changes::utf16_len(&text);
        let batch: Vec<UpdateJson> = (0..513).map(|_| update("c1", json!([len16]))).collect();

        changes::take_walk_counts();
        ha.push(Ok(&fx.workspace), 0, None, batch).await.unwrap();
        assert_eq!(
            changes::take_walk_counts(),
            changes::WalkCounts::default(),
            "the fold read or copied the text"
        );

        {
            let st = ha.session().lock_state();
            assert!(st.text == text, "the text is the one the push met");
            assert_eq!(st.len16, len16);
            assert_eq!(st.version, 513);
            assert_eq!(st.log.len(), DOC_LOG_MAX_UPDATES.min(513));
            assert_eq!(st.log_base + st.log.len() as u64, 513);
            assert!(st
                .log
                .iter()
                .all(|entry| entry.changes.sections == [Section::Retain(len16)]));
            assert!(st.session_state.is_dirty());
            assert!(
                !st.recovery_pending,
                "a committed push leaves its session's record not due"
            );
        }
        let a_frames = drain(&mut rxa);
        assert_eq!(types(&a_frames), ["updates", "push-ok"]);
        assert_eq!(a_frames[0]["version"], 0);
        assert_eq!(a_frames[0]["updates"].as_array().unwrap().len(), 513);
        assert_eq!(a_frames[1]["version"], 513);
        let b_frames = drain(&mut rxb);
        assert_eq!(types(&b_frames), ["updates"]);
        assert_eq!(b_frames[0]["updates"].as_array().unwrap().len(), 513);
    }

    #[tokio::test]
    async fn reconnect_version_gets_incremental_catchup_with_flush_state() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "a"]]))],
        )
        .await
        .unwrap();
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([1, [0, "b"]]))],
        )
        .await
        .unwrap();
        ha.push(
            Ok(&fx.workspace),
            2,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();

        // A reconnect that confirmed v1 gets exactly v1..v3 plus the
        // conflict + flush state, not a snapshot.
        let (_hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["updates"].as_array().unwrap().len(), 2);
        assert_eq!(frames[1]["type"], "conflict");
        assert_eq!(frames[1]["active"], false);
        assert_eq!(frames[2]["type"], "flush");
        assert_eq!(frames[2]["dirty"], true);

        // An explicit pull answers the same shape.
        drain(&mut rxa);
        ha.pull(2, None);
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["version"], 2);
        assert_eq!(frames[0]["updates"].as_array().unwrap().len(), 1);

        // A pull at the current version has nothing to say.
        ha.pull(3, None);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn log_ring_evicts_and_reconnect_below_base_snapshots() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // One oversized update blows the byte cap and evicts itself.
        let big = "x".repeat(DOC_LOG_MAX_BYTES + 1024);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, big]]))],
        )
        .await
        .unwrap();
        {
            let st = ha.session().lock_state();
            assert_eq!(st.version, 1);
            assert_eq!(st.log_base, 1, "oversized entry evicted immediately");
            assert!(st.log.is_empty());
            assert_eq!(st.log_bytes, 0);
        }

        // A reconnect below the base cannot be served incrementally.
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", Some(0)).await;
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["version"], 1);

        // The count cap holds too.
        for version in 1..=(DOC_LOG_MAX_UPDATES as u64 + 10) {
            ha.push(
                Ok(&fx.workspace),
                version,
                None,
                vec![update("c1", json!([version_len(&ha)]))],
            )
            .await
            .unwrap();
        }
        let st = ha.session().lock_state();
        assert!(st.log.len() <= DOC_LOG_MAX_UPDATES);
        assert_eq!(st.log_base + st.log.len() as u64, st.version);
    }

    // ---- the session object's id ------------------------------------------

    /// An id no session object has.
    const ANOTHER_EPOCH: &str = "00000000000000000000000000000000";

    fn types(frames: &[Value]) -> Vec<&str> {
        frames.iter().map(|f| f["type"].as_str().unwrap()).collect()
    }

    /// Age `session`'s detach past the grace so the next reap pass drops it.
    fn backdate_detach(session: &Arc<DocSession>) {
        session.detached_at.store(
            now_unix_millis() - DOC_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
    }

    #[tokio::test]
    async fn epoch_differs_between_two_objects_of_one_path() {
        let fx = fixture(&[("a.md", "base")]);

        // A session, reaped clean, then the next attach's session.
        let (first, mut frames) = attach(&fx, "a.md", "w1", None).await;
        let first_epoch = first.session().epoch().to_string();
        assert_eq!(drain(&mut frames)[0]["epoch"], first_epoch.as_str());
        let first_session = Arc::clone(first.session());
        drop(first);
        backdate_detach(&first_session);
        fx.registry.reap_pass();
        assert_eq!(
            fx.registry.lock_sessions().len(),
            0,
            "the clean session is reaped"
        );
        let (second, mut frames) = attach(&fx, "a.md", "w2", None).await;
        let second_epoch = second.session().epoch().to_string();
        let snapshot = &drain(&mut frames)[0];
        assert_eq!(
            snapshot["version"], 0,
            "the same number as the first object's"
        );
        assert_eq!(snapshot["epoch"], second_epoch.as_str());
        assert_ne!(first_epoch, second_epoch, "two objects, one id");

        // An object rebuilt from a recovery record, as after a restart: the
        // record's version and text, and an id of its own.
        second
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            sidecar_record(&fx, "a.md").is_file(),
            "the record is stored"
        );
        drop(second);
        let restarted = Arc::new(DocRegistry::new());
        let mut recovered = restarted
            .attach(&fx.workspace, "a.md", "w3", None)
            .await
            .expect("attach over the record");
        let mut frames = recovered.take_frames();
        let snapshot = &drain(&mut frames)[0];
        assert_eq!(snapshot["version"], 1, "the record's version");
        assert_eq!(snapshot["doc"], "basex", "the record's text");
        let recovered_epoch = recovered.session().epoch().to_string();
        assert_eq!(snapshot["epoch"], recovered_epoch.as_str());
        assert_ne!(
            recovered_epoch, second_epoch,
            "a recovered object is another object"
        );
        assert_ne!(recovered_epoch, first_epoch);
        let mut numbers = Vec::new();
        for epoch in [&first_epoch, &second_epoch, &recovered_epoch] {
            assert_eq!(epoch.len(), 32, "128 bits as hex: {epoch}");
            numbers.push(u128::from_str_radix(epoch, 16).expect("hex"));
            assert_ne!(epoch.as_str(), ANOTHER_EPOCH);
        }
        // Random bits, not a count: three in a row are nowhere near each
        // other, which three steps of any counter would be.
        for pair in numbers.windows(2) {
            assert!(
                pair[0].abs_diff(pair[1]) > 1 << 64,
                "two ids as close as a counter's: {numbers:x?}"
            );
        }
    }

    #[tokio::test]
    async fn epoch_differs_between_two_recoveries_of_one_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            sidecar_record(&fx, "a.md").is_file(),
            "the record is stored"
        );
        drop(handle);

        // Two restarts over the one record: each builds its object from it.
        let mut epochs = Vec::new();
        for window in ["w2", "w3"] {
            let restarted = Arc::new(DocRegistry::new());
            let mut recovered = restarted
                .attach(&fx.workspace, "a.md", window, None)
                .await
                .expect("attach over the record");
            let mut frames = recovered.take_frames();
            let snapshot = &drain(&mut frames)[0];
            assert_eq!(snapshot["version"], 1, "the record's version");
            assert_eq!(snapshot["doc"], "basex", "the record's text");
            let epoch = recovered.session().epoch().to_string();
            assert_eq!(snapshot["epoch"], epoch.as_str());
            epochs.push(epoch);
        }
        assert_ne!(
            epochs[0], epochs[1],
            "two objects rebuilt from one record share an id"
        );
        let numbers: Vec<u128> = epochs
            .iter()
            .map(|epoch| u128::from_str_radix(epoch, 16).expect("hex"))
            .collect();
        assert!(
            numbers[0].abs_diff(numbers[1]) > 1 << 64,
            "two ids as close as a counter's: {numbers:x?}"
        );
    }

    #[tokio::test]
    async fn epoch_is_written_to_no_recovery_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([4, [0, "x"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let stored = std::fs::read_to_string(sidecar_record(&fx, "a.md")).unwrap();
        assert!(
            !stored.contains(handle.session().epoch()),
            "the record names the session object: {stored}"
        );
        assert!(!stored.contains("epoch"), "{stored}");
    }

    /// One living object keeps its id through everything that changes its
    /// text or its log: a push, an HTTP replacement, a disk merge, a reload
    /// from disk and the eviction of its log.
    #[tokio::test]
    async fn epoch_stays_through_updates_merges_and_log_eviction() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        let mut seen = Vec::new();
        let mut collect = |rx: &mut mpsc::UnboundedReceiver<String>| {
            for frame in drain(rx) {
                if matches!(
                    frame["type"].as_str(),
                    Some("snapshot" | "updates" | "push-ok" | "push-stale")
                ) {
                    seen.push(frame);
                }
            }
        };

        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        collect(&mut rxa);
        ha.session().apply_replace("$http", "abcd").unwrap();
        collect(&mut rxa);
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        fx.external_write("a.md", "abcd disk");
        reconcile_session(ha.session(), &fx.workspace).await;
        collect(&mut rxa);
        assert_eq!(ha.session().authority_view().0, "abcd disk");
        fx.external_write("a.md", "reloaded");
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        collect(&mut rxa);
        // An unchanged reload answers with a snapshot.
        assert_eq!(
            ha.session()
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        collect(&mut rxa);
        // One oversized update evicts the whole log.
        let len = ha.session().lock_state().len16;
        let version = ha.session().lock_state().version;
        let big = "x".repeat(DOC_LOG_MAX_BYTES + 1024);
        ha.push(
            Ok(&fx.workspace),
            version,
            None,
            vec![update("c1", json!([len, [0, big]]))],
        )
        .await
        .unwrap();
        collect(&mut rxa);
        {
            let st = ha.session().lock_state();
            assert_eq!(st.log_base, st.version, "the log is evicted");
        }
        ha.pull(0, None);
        collect(&mut rxa);

        let kinds: Vec<&str> = seen.iter().map(|f| f["type"].as_str().unwrap()).collect();
        for kind in ["updates", "push-ok", "push-stale", "snapshot"] {
            assert!(kinds.contains(&kind), "no {kind} frame was read: {kinds:?}");
        }
        for frame in &seen {
            assert_eq!(frame["epoch"], epoch.as_str(), "{frame}");
        }
        assert_eq!(ha.session().epoch(), epoch);
        assert_eq!(
            ha.session().http_read_view().epoch.as_deref(),
            Some(epoch.as_str())
        );
        assert_eq!(
            ha.session().http_write_view().epoch.as_deref(),
            Some(epoch.as_str())
        );
    }

    #[tokio::test]
    async fn epoch_resume_is_incremental_only_for_the_object_it_names() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "a"]]))],
        )
        .await
        .unwrap();
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([1, [0, "b"]]))],
        )
        .await
        .unwrap();

        // This object, current: an empty opening frame, then the state.
        let (_h, mut rx) = attach_naming(&fx, "a.md", "w2", Some(2), Some(&epoch)).await;
        let frames = drain(&mut rx);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(
            frames[0],
            json!({"type": "updates", "version": 2, "epoch": epoch, "updates": []})
        );

        // This object, behind: the opening frame carries what was missed.
        let (_h, mut rx) = attach_naming(&fx, "a.md", "w3", Some(1), Some(&epoch)).await;
        let frames = drain(&mut rx);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["epoch"], epoch.as_str());
        assert_eq!(frames[0]["updates"].as_array().unwrap().len(), 1);

        // Another object's id at versions inside this object's log.
        for version in [0, 1, 2] {
            let (_h, mut rx) =
                attach_naming(&fx, "a.md", "w4", Some(version), Some(ANOTHER_EPOCH)).await;
            let frames = drain(&mut rx);
            assert_eq!(
                types(&frames),
                ["snapshot"],
                "version {version}: {frames:?}"
            );
            assert_eq!(frames[0]["version"], 2);
            assert_eq!(frames[0]["doc"], "ab");
            assert_eq!(frames[0]["epoch"], epoch.as_str());
        }

        // No id, wherever the version is: a snapshot of this object.
        for (window, version) in [("w5", 2), ("w6", 1), ("w7", 9)] {
            let (_h, mut rx) = attach(&fx, "a.md", window, Some(version)).await;
            let frames = drain(&mut rx);
            assert_eq!(
                types(&frames),
                ["snapshot"],
                "version {version}: {frames:?}"
            );
            assert_eq!(frames[0]["doc"], "ab");
            assert_eq!(frames[0]["epoch"], epoch.as_str());
        }
    }

    #[tokio::test]
    async fn epoch_resume_below_the_log_base_gets_a_snapshot_naming_the_object() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        let big = "x".repeat(DOC_LOG_MAX_BYTES + 1024);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, big]]))],
        )
        .await
        .unwrap();
        assert_eq!(ha.session().lock_state().log_base, 1);

        let (_h, mut rx) = attach_naming(&fx, "a.md", "w2", Some(0), Some(&epoch)).await;
        let frames = drain(&mut rx);
        assert_eq!(types(&frames), ["snapshot"]);
        assert_eq!(frames[0]["version"], 1);
        assert_eq!(frames[0]["epoch"], epoch.as_str(), "eviction keeps the id");
    }

    #[tokio::test]
    async fn epoch_pull_is_incremental_only_for_the_object_it_names() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let epoch = ha.session().epoch().to_string();
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "a"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);

        ha.pull(0, None);
        assert_eq!(types(&drain(&mut rxa)), ["updates"]);
        ha.pull(0, Some(&epoch));
        let frames = drain(&mut rxa);
        assert_eq!(types(&frames), ["updates"]);
        assert_eq!(frames[0]["epoch"], epoch.as_str());
        ha.pull(0, Some(ANOTHER_EPOCH));
        assert_eq!(types(&drain(&mut rxa)), ["snapshot"]);
        // At the current version: nothing for this object, a snapshot for
        // a version read from another.
        ha.pull(1, Some(&epoch));
        ha.pull(1, None);
        assert_eq!(drain(&mut rxa).len(), 0);
        ha.pull(1, Some(ANOTHER_EPOCH));
        assert_eq!(types(&drain(&mut rxa)), ["snapshot"]);
    }

    #[tokio::test]
    async fn epoch_push_naming_another_object_changes_nothing() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        let epoch = ha.session().epoch().to_string();
        drain(&mut rxa);
        drain(&mut rxb);

        // The version matches: the id alone refuses it.
        let err = ha
            .push(
                Ok(&fx.workspace),
                0,
                Some(ANOTHER_EPOCH),
                vec![update("c1", json!([2, [0, "c"]]))],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::WrongEpoch), "{err:?}");
        // At a stale version too: no `push-stale` answers a version that
        // was read from another object.
        let err = ha
            .push(
                Ok(&fx.workspace),
                7,
                Some(ANOTHER_EPOCH),
                vec![update("c1", json!([2, [0, "c"]]))],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::WrongEpoch), "{err:?}");
        {
            let st = ha.session().lock_state();
            assert_eq!(st.text, "ab", "a refused push must not touch the authority");
            assert_eq!(st.version, 0);
            assert!(st.log.is_empty());
            assert!(!st.session_state.is_dirty());
            assert!(!st.recovery_pending);
        }
        assert_eq!(
            drain(&mut rxa).len(),
            0,
            "a refused push answers nothing here"
        );
        assert_eq!(drain(&mut rxb).len(), 0, "a refused push fans nothing");

        // The object's own id, and none, are applied.
        ha.push(
            Ok(&fx.workspace),
            0,
            Some(&epoch),
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([3, [0, "d"]]))],
        )
        .await
        .unwrap();
        assert_eq!(ha.session().authority_view().0, "abcd");
    }

    /// Identity retain over the current doc, as a raw section value.
    fn version_len(handle: &DocAttachHandle) -> Value {
        let st = handle.session().lock_state();
        json!(st.len16)
    }

    #[tokio::test]
    async fn cursor_clamps_fans_to_others_and_cleans_up() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        ha.cursor(3, 9999);
        assert_eq!(drain(&mut rxa).len(), 0, "own cursor is not echoed");
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "cursor");
        assert_eq!(frames[0]["id"], ha.attach_id());
        assert_eq!(frames[0]["w"], "w1");
        assert_eq!(frames[0]["anchor"], 3);
        assert_eq!(frames[0]["head"], 5, "head clamps to len16");

        // A later attach sees the cursor in its snapshot.
        let (_hc, mut rxc) = attach(&fx, "a.md", "w3", None).await;
        let frames = drain(&mut rxc);
        assert_eq!(frames[0]["cursors"][0]["id"], ha.attach_id());

        // Detach fans cursor-gone to the survivors.
        let a_id = ha.attach_id();
        drop(ha);
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "cursor-gone");
        assert_eq!(frames[0]["id"], a_id);
        assert_eq!(hb.session().attach_count(), 2);
    }

    #[tokio::test]
    async fn flush_debounces_writes_and_stamps_token() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);

        // Inside the debounce window nothing flushes.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "ab");
        assert_eq!(drain(&mut rxa).len(), 0);

        // Past the debounce the write lands, the token is adopted, and
        // the clients hear about it.
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "abc");
        assert!(fx.self_writes.should_suppress("a.md"));
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "flush");
        assert_eq!(frames[0]["dirty"], false);
        assert!(frames[0]["mtime_ns"].is_string());
        let st = ha.session().lock_state();
        assert!(!st.session_state.is_dirty());
        assert!(st.flushed_mtime_ns.is_some());
        assert_eq!(frames[0]["size"], 3);
        assert_eq!(frames[0]["size"], fx.workspace.stat("a.md").unwrap().size);
    }

    #[tokio::test]
    async fn clean_reattach_receives_the_flushed_size() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let saved = drain(&mut rxa);
        let (_hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let frames = drain(&mut rxb);
        let flush = frames.iter().find(|f| f["type"] == "flush").unwrap();
        assert_eq!(flush["dirty"], false);
        assert_eq!(flush["mtime_ns"], saved[0]["mtime_ns"]);
        assert_eq!(flush["size"], 3);
        assert_eq!(flush["size"], saved[0]["size"]);
        assert_eq!(flush["size"], fx.workspace.stat("a.md").unwrap().size);
    }

    #[tokio::test]
    async fn snapshot_attach_receives_the_flushed_size() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let saved = drain(&mut rxa);
        let text = fx.workspace.read_text("a.md").unwrap();
        assert_eq!(text, "abc");

        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        let frames = drain(&mut rxb);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["dirty"], false);
        assert_eq!(frames[0]["mtime_ns"], saved[0]["mtime_ns"]);
        assert_eq!(frames[0]["size"], text.len() as u64);
        assert_eq!(frames[0]["size"], fx.workspace.stat("a.md").unwrap().size);
    }

    #[tokio::test]
    async fn edit_during_flush_keeps_the_session_dirty() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "v1"]]))],
        )
        .await
        .unwrap();

        // Interleave: capture the flush job, then land another edit
        // before the write "completes".
        let job = ha.session().begin_flush().expect("dirty session");
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([2, [0, "+"]]))],
        )
        .await
        .unwrap();
        fx.workspace
            .write_text_if_unchanged(
                "a.md",
                job.expected_mtime_ns,
                job.expected_disk.as_deref(),
                &job.text,
            )
            .unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        {
            let mut slot = ha.session().record_slot.lock().await;
            ha.session()
                .finish_flush(&mut slot, job.epoch, &stat, &job.text);
        }

        let st = ha.session().lock_state();
        assert!(
            st.session_state.is_dirty(),
            "the mid-flight edit must survive as dirt"
        );
        assert_eq!(st.flushed_mtime_ns, stat.mtime_ns, "token still adopted");
        drop(st);
        let frames = drain(&mut rxa);
        let flush = frames.last().unwrap();
        assert_eq!(flush["type"], "flush");
        assert_eq!(flush["dirty"], true);
    }

    #[tokio::test]
    async fn external_edit_after_intermediate_flush_enters_retained_conflict() {
        let baseline = "MAT-C-V1-123\n";
        let flushed_prefix = "MAT-C-TYPED-12";
        let intermediate = format!("{flushed_prefix}{baseline}");
        let local = "MAT-C-TYPED-123 MAT-C-V1-123\n";
        let disk = "MAT-C-V2-123\n";
        let baseline_len = changes::utf16_len(baseline);
        let prefix_len = changes::utf16_len(flushed_prefix);
        let fx = fixture(&[("a.md", baseline)]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Capture a flush after only a prefix of the browser's typed
        // input, then land the rest while that write is in flight.
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, flushed_prefix], baseline_len]))],
        )
        .await
        .unwrap();
        let job = ha.session().begin_flush().expect("dirty session");
        assert_eq!(&*job.text, intermediate);
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([prefix_len, [0, "3 "], baseline_len]))],
        )
        .await
        .unwrap();
        fx.workspace
            .write_text_if_unchanged(
                "a.md",
                job.expected_mtime_ns,
                job.expected_disk.as_deref(),
                &job.text,
            )
            .unwrap();
        let stat = fx.workspace.stat("a.md").unwrap();
        {
            let mut slot = ha.session().record_slot.lock().await;
            ha.session()
                .finish_flush(&mut slot, job.epoch, &stat, &job.text);
        }

        {
            let st = ha.session().lock_state();
            assert_eq!(st.baseline.content, intermediate);
            assert_eq!(st.baseline.authority_version, job.epoch);
            assert_eq!(st.text, local);
            assert!(st.session_state.is_dirty(), "the newer input stays dirty");
        }
        drain(&mut rxa);

        fx.external_write("a.md", disk);
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(matches!(
            ha.session().lock_state().session_state,
            SessionState::Observing {
                dirty_since: Some(_),
                ..
            }
        ));
        assert_eq!(drain(&mut rxa).len(), 0, "first observation only parks");

        // Relative to the intermediate durable ancestor, the disk side
        // deletes the typed prefix while the authority extends that
        // prefix. This is a real overlap, unlike the existing V1-based
        // control, so retaining all three sides is the correct result.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        {
            let st = ha.session().lock_state();
            let SessionState::Conflicted(conflict) = &st.session_state else {
                panic!("the corroborated overlap must enter Conflicted");
            };
            assert_eq!(st.baseline.content, intermediate);
            assert_eq!(st.text, local);
            assert_eq!(conflict.baseline_version, content_hash(&intermediate));
            assert_eq!(conflict.disk_version, content_hash(disk));
            assert_eq!(conflict.authority_version, st.version);
            assert_eq!(conflict.disk_version, content_hash(disk));
        }
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "the conflict transition fans once");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
        assert!(
            ha.session().begin_flush().is_none(),
            "the retained conflict pauses automatic flushes"
        );
    }

    #[tokio::test]
    async fn detach_forces_flush_grace_reaps_and_reattach_within_grace_is_incremental() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "typed"]]))],
        )
        .await
        .unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);

        // The last detach requests a prompt flush; the pass honors it
        // without waiting out the debounce.
        assert!(session.lock_state().flush_now);
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "typed");

        // Within grace the session survives, so a versioned reattach
        // takes the incremental path (here: already current, so an empty
        // opening frame and the conflict/flush state restate, no snapshot).
        let epoch = session.epoch().to_string();
        let (hb, mut rxb) = resume(&fx, "a.md", "w2", 1).await;
        let frames = drain(&mut rxb);
        assert_eq!(
            types(&frames),
            ["updates", "conflict", "flush"],
            "{frames:?}"
        );
        assert_eq!(frames[0]["updates"], json!([]));
        assert_eq!(frames[1]["active"], false);
        assert!(Arc::ptr_eq(hb.session(), &session), "same session reused");
        drop(hb);

        // Not yet aged: the reaper leaves it.
        fx.registry.reap_pass();
        assert_eq!(fx.registry.lock_sessions().len(), 1);

        // Aged past grace and clean: reaped, and the next attach
        // starts a fresh session from disk.
        session.detached_at.store(
            now_unix_millis() - DOC_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        fx.registry.reap_pass();
        assert_eq!(fx.registry.lock_sessions().len(), 0);
        assert!(session.closed.load(Ordering::Relaxed));
        let (hc, mut rxc) = attach_naming(&fx, "a.md", "w3", Some(1), Some(&epoch)).await;
        let frames = drain(&mut rxc);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["doc"], "typed");
        assert_eq!(frames[0]["version"], 0, "fresh session, fresh log");
        assert!(!Arc::ptr_eq(hc.session(), &session));
    }

    #[tokio::test]
    async fn reaper_spares_dirty_sessions() {
        let fx = fixture(&[("a.md", "")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "unsaved"]]))],
        )
        .await
        .unwrap();
        let session = Arc::clone(ha.session());
        drop(ha);
        session.detached_at.store(
            now_unix_millis() - DOC_DETACH_GRACE.as_millis() as i64 - 1_000,
            Ordering::Relaxed,
        );
        fx.registry.reap_pass();
        assert_eq!(
            fx.registry.lock_sessions().len(),
            1,
            "unflushed content must never be reaped away"
        );
    }

    /// The record on disk for `path`: its lifecycle word and its text, or
    /// what the store holds instead.
    fn record_on_disk(fx: &Fixture, path: &str) -> String {
        match recovery::read(&fx.workspace, RecoveryKind::Document, path) {
            Ok(recovery::Stored::Record(record)) => {
                let lifecycle = match record.lifecycle {
                    RecoveryState::Dirty => "dirty",
                    RecoveryState::Conflicted { .. } => "conflicted",
                    RecoveryState::Clean => "clean",
                    RecoveryState::Removed => "removed",
                };
                format!("{lifecycle} {}", record.authority.content)
            }
            Ok(recovery::Stored::Missing) => "missing".into(),
            Ok(_) | Err(_) => "other".into(),
        }
    }

    /// A clean session the reaper closed, beside the session an attach
    /// built at its path since.
    async fn reaped_and_replaced(fx: &Fixture) -> (Arc<DocSession>, DocAttachHandle) {
        let (first, _frames) = attach(fx, "a.md", "w1", None).await;
        let reaped = Arc::clone(first.session());
        drop(first);
        backdate_detach(&reaped);
        fx.registry.reap_pass();
        assert!(reaped.closed.load(Ordering::Relaxed), "fixture: reaped");
        let (second, _frames) = attach(fx, "a.md", "w2", None).await;
        assert!(!Arc::ptr_eq(second.session(), &reaped), "fixture: replaced");
        (reaped, second)
    }

    /// A session the reaper closed writes no record afterwards: a reconcile
    /// that took it before its close and runs after the session that
    /// replaced it at its path stored its own record leaves that record as
    /// it is, rather than removing it for the closed session's clean state.
    #[tokio::test]
    async fn a_reaped_sessions_late_reconcile_leaves_its_replacements_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (reaped, second) = reaped_and_replaced(&fx).await;
        second
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c2", json!([4, [0, " typed"]]))],
            )
            .await
            .unwrap();
        second
            .session()
            .persist_record(&fx.workspace)
            .await
            .expect("the replacement's record");
        assert_eq!(record_on_disk(&fx, "a.md"), "dirty base typed", "fixture");
        reconcile_session(&reaped, &fx.workspace).await;
        assert_eq!(
            record_on_disk(&fx, "a.md"),
            "dirty base typed",
            "the replacement's record after a late reconcile of the reaped session"
        );
    }

    /// A classic write that reaches a session the reaper closed, after its
    /// route looked the session up, takes nothing and leaves no record: the
    /// write is judged again by what holds the path now.
    #[tokio::test]
    async fn a_classic_write_to_a_reaped_session_takes_nothing_and_writes_no_record() {
        let fx = fixture(&[("a.md", "base")]);
        let (reaped, second) = reaped_and_replaced(&fx).await;
        drop(second);
        let view = reaped.http_write_view();
        let outcome = reaped
            .apply_http_replace(
                &fx.workspace,
                "$http",
                "zombie",
                WritePreconditions {
                    authority_version: Some(view.authority_version),
                    expected_mtime_ns: view.disk_mtime_ns,
                    authority_epoch: view.epoch.clone(),
                    ..WritePreconditions::default()
                },
                fx.registry.freezes(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await;
        let _ = reaped.persist_record(&fx.workspace).await;
        assert_eq!(
            (
                matches!(outcome, Ok(HttpReplaceOutcome::Applied { .. })),
                reaped.http_read_view().content,
                record_on_disk(&fx, "a.md"),
            ),
            (false, "base".to_string(), "missing".to_string()),
            "(applied, the reaped session's text, the record) after a classic write to it"
        );
    }

    /// The reaper does not close a session while one of its record writes is
    /// in flight, which could land after the close: it reaps the session at a
    /// later pass, once the write ended.
    #[tokio::test]
    async fn the_reaper_leaves_a_session_whose_record_write_is_in_flight() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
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

    /// A store gate, with the ends a test keeps.
    fn store_gate() -> (
        StoreGate,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    ) {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed) = std::sync::mpsc::channel();
        (
            StoreGate {
                entered: entered_tx,
                release: release_rx,
                landed: landed_tx,
            },
            entered,
            release,
            landed,
        )
    }

    /// Whether `rx` hears within ten seconds, waited for off the runtime.
    async fn heard_within(rx: std::sync::mpsc::Receiver<()>) -> bool {
        tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)).is_ok())
            .await
            .unwrap()
    }

    /// A record write whose caller is dropped while its IO runs keeps the
    /// session's record lock until that IO has landed: the reaper leaves the
    /// session meanwhile, so the write, captured from the session's older
    /// state, cannot land after the record of a session that took its path
    /// since. Here the dropped write removes a clean session's record; the
    /// edit typed into the session that holds the path next keeps its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_write_whose_caller_is_dropped_keeps_its_lock_until_it_lands() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        backdate_detach(&session);
        let (gate, entered, release, landed) = store_gate();
        session.test_hold_next_store(gate);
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
        // The page types into what holds the path now, and its record is
        // written; a reaped session's removal is still in flight.
        // Its push waits for the slot the dropped removal's job holds.
        let (next, _next_frames) = attach(&fx, "a.md", "w2", None).await;
        let typing = {
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                let pushed = next
                    .push(
                        Ok(&workspace),
                        0,
                        None,
                        vec![update("c2", json!([4, [0, " typed"]]))],
                    )
                    .await;
                (next, pushed)
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = release.send(());
        assert!(heard_within(landed).await, "fixture: the removal landed");
        let (next, pushed) = tokio::time::timeout(Duration::from_secs(10), typing)
            .await
            .expect("the typed edit's push ended")
            .unwrap();
        pushed.expect("the typed edit is recorded");
        next.session()
            .persist_record(&fx.workspace)
            .await
            .expect("the typed edit's record");
        assert_eq!(
            (reaped_while_in_flight, record_on_disk(&fx, "a.md")),
            (false, "dirty base typed".to_string()),
            "(reaped while a dropped caller's removal was in flight, the record after it landed)"
        );
    }

    /// A reload that leaves a detached conflicted session clean removes its
    /// record before the reaper can close the session: a reap pass between
    /// the reload and the route's own record step strands no record of the
    /// conflict for the next open to bring back.
    #[tokio::test]
    async fn a_reload_reaped_before_its_record_step_leaves_no_record() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        session
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        session.persist_record(&fx.workspace).await.unwrap();
        assert!(
            record_on_disk(&fx, "a.md").starts_with("conflicted"),
            "fixture: the conflict's record"
        );
        drop(handle);
        backdate_detach(&session);
        let resolution = session
            .reload_from_disk(&fx.workspace, fx.registry.freezes(), &ChosenOver::UNNAMED)
            .await;
        fx.registry.reap_pass();
        session.persist_recovery(&fx.workspace).await;
        assert_eq!(
            (
                resolution == Resolution::Resolved,
                record_on_disk(&fx, "a.md")
            ),
            (true, "missing".to_string()),
            "(resolved, the record) after a reload the reaper closed before its record step"
        );
    }

    /// The reaper does not close a clean session whose record removal is
    /// still due (a removal that failed): the flusher's next tick removes
    /// the record, and only then is the session reaped.
    #[tokio::test]
    async fn the_reaper_leaves_a_clean_session_whose_record_removal_is_due() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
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

    /// A change of a session's state that a test cancels at its record step.
    #[derive(Clone, Copy, Debug)]
    enum Change {
        /// A reload that resolves a conflict to the file's text.
        ReloadToClean,
        /// A reload that resolves a conflict whose file is gone.
        ReloadToRemoved,
    }

    /// Every change of a session's state records itself: a reload whose
    /// caller is dropped (a cancelled request) while its record step waits
    /// for the record lock leaves the session's record due, so the flusher's
    /// next tick writes or removes it before the reaper may close the
    /// session. Here that tick was writing the record of the state the
    /// session held before the change; no record of a conflict the person
    /// resolved is left for the next open to bring back. A flush, and so an
    /// overwrite, takes the slot before it publishes and settles its record
    /// under the hold in which it takes its write in, in a task its caller's
    /// drop does not cancel, so no flush changes the session while its record
    /// step waits for that lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_whose_record_step_is_cancelled_strands_no_record() {
        for change in [Change::ReloadToClean, Change::ReloadToRemoved] {
            let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
            let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(handle.session());
            session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
            fx.external_write("a.md", "alpha disk\nbeta\n");
            let stat = fx.workspace.stat("a.md").unwrap();
            session
                .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
                .await;
            session.persist_record(&fx.workspace).await.unwrap();
            let before = record_on_disk(&fx, "a.md");
            assert!(
                before.starts_with("conflicted"),
                "fixture: {change:?}: {before}"
            );
            if matches!(change, Change::ReloadToRemoved) {
                std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
            }
            drop(handle);
            backdate_detach(&session);
            // The flusher's tick writes the record of the state the session
            // holds now, under the record lock ...
            let (gate, entered, release, landed) = store_gate();
            session.test_mark_record_pending();
            session.test_hold_next_store(gate);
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
                            .reload_from_disk(
                                &fx.workspace,
                                fx.registry.freezes(),
                                &ChosenOver::UNNAMED,
                            )
                            .await;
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
            // The flusher's next tick, then the reaper.
            session.persist_pending_recovery(&fx.workspace).await;
            fx.registry.reap_pass();
            assert_eq!(
                (
                    record_on_disk(&fx, "a.md"),
                    session.closed.load(Ordering::SeqCst)
                ),
                ("missing".to_string(), true),
                "(the record, the session reaped) after {change:?} was cancelled at its record step"
            );
        }
    }

    /// A reload that resolves records the state it leaves before it lets go
    /// of `io_lock`, and the state it leaves says its record is due: a reap
    /// pass between the reload's change of the session and its record step
    /// leaves the session, and the record step removes the record of the
    /// conflict it resolved.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reap_between_a_reloads_change_and_its_record_step_leaves_the_session() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        session
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        session.persist_record(&fx.workspace).await.unwrap();
        drop(handle);
        backdate_detach(&session);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_after_resolve(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let reloading = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                session
                    .reload_from_disk(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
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
                record_on_disk(&fx, "a.md"),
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

    /// A resolve that reaches a session a close took, after its route looked
    /// the session up, changes nothing: an overwrite writes neither the file
    /// nor a record.
    #[tokio::test]
    async fn a_closed_sessions_overwrite_writes_nothing() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .session()
            .apply_replace("c1", "alpha local\nbeta\n")
            .unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle
            .session()
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let record_before = record_on_disk(&fx, "a.md");
        let resolution = session
            .overwrite_conflict(
                &fx.workspace,
                &fx.self_writes,
                &Freezes::default(),
                &ChosenOver::UNNAMED,
            )
            .await;
        assert_eq!(
            (
                resolution == Resolution::Resolved,
                fx.workspace.read_text("a.md").unwrap(),
                record_on_disk(&fx, "a.md"),
            ),
            (false, "alpha disk\nbeta\n".to_string(), record_before),
            "(resolved, the file, the record) after an overwrite of a closed session"
        );
    }

    /// A reload that reaches a session a close took, after its route looked
    /// the session up, changes nothing: the session keeps its text and its
    /// conflict, and its record stays as the close left it.
    #[tokio::test]
    async fn a_closed_sessions_reload_changes_nothing() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        handle
            .session()
            .apply_replace("c1", "alpha local\nbeta\n")
            .unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle
            .session()
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let record_before = record_on_disk(&fx, "a.md");
        let resolution = session
            .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
            .await;
        assert_eq!(
            (
                resolution,
                session.http_read_view().content,
                record_on_disk(&fx, "a.md"),
            ),
            (
                Resolution::Closed,
                "alpha local\nbeta\n".to_string(),
                record_before
            ),
            "(the resolution, the closed session's text, the record) after a reload of it"
        );
    }

    /// A session a close took, met while the editors are frozen, answers
    /// that they are frozen, not that it closed: a classic write and both
    /// resolves are refused as frozen, so the route judges nothing again
    /// while a close is under way.
    #[tokio::test]
    async fn a_closed_session_met_while_frozen_answers_frozen() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;
        assert!(session.closed.load(Ordering::Relaxed), "fixture: closed");
        let _frozen = fx.registry.freeze();
        let view = session.http_write_view();
        let write = session
            .apply_http_replace(
                &fx.workspace,
                "$http",
                "zombie",
                WritePreconditions {
                    authority_version: Some(view.authority_version),
                    expected_mtime_ns: view.disk_mtime_ns,
                    authority_epoch: view.epoch.clone(),
                    ..WritePreconditions::default()
                },
                fx.registry.freezes(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await;
        let reload = session
            .reload_from_disk(&fx.workspace, fx.registry.freezes(), &ChosenOver::UNNAMED)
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
            "(the write answered frozen, the reload, the overwrite) of a closed session while frozen"
        );
    }

    /// A close sets `closed` under the session's record lock, after its own
    /// last record write: a record write that waited for the lock behind
    /// that one ends before the session is closed, so none of the closed
    /// session's lands after its replacement's.
    #[tokio::test]
    async fn a_close_closes_a_session_only_after_a_record_write_queued_behind_its_own() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
        let session = Arc::clone(handle.session());
        drop(handle);
        let (close_entered_tx, close_entered) = tokio::sync::oneshot::channel();
        let (close_release, close_release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: close_entered_tx,
            release: close_release_rx,
        });
        let close = {
            let registry = Arc::clone(&fx.registry);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                registry
                    .close_all_at_shutdown(Some(&workspace), &SelfWrites::new(), StopKind::Exit)
                    .await
            })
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
        // The queued write waits for the record lock the close holds.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (queued_entered_tx, queued_entered) = tokio::sync::oneshot::channel();
        let (queued_release, queued_release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: queued_entered_tx,
            release: queued_release_rx,
        });
        let _ = close_release.send(());
        tokio::time::timeout(Duration::from_secs(10), queued_entered)
            .await
            .expect("the queued record write took the lock next")
            .expect("gate");
        // Time for a close that did not wait for the lock to set `closed`.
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

    /// A conflicted session holding `local` over `disk`, the file then
    /// changed again by another writer.
    async fn conflicted_then_changed_again(
        fx: &Fixture,
    ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
        let (handle, mut frames) = attach(fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .session()
            .apply_replace("c1", "alpha local\nbeta\n")
            .unwrap();
        fx.external_write("a.md", "alpha disk\nbeta\n");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle
            .session()
            .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
            .await;
        assert!(
            handle.session().conflict_baseline().is_some(),
            "fixture: conflicted"
        );
        drain(&mut frames);
        (handle, frames)
    }

    /// An overwrite whose write meets a file changed again since the
    /// conflict was captured resolves nothing and keeps the session in the
    /// conflict it held, its pages and its record saying so, rather than
    /// leaving it dirty over the newer file. The newer write lands after the
    /// overwrite's look found the file its conflict holds, and before its
    /// write: one that lands before the look is refused by the look.
    #[tokio::test]
    async fn an_overwrite_that_meets_a_newer_disk_write_keeps_the_session_conflicted() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, mut frames) = conflicted_then_changed_again(&fx).await;
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_write(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let overwrite = {
            let session = Arc::clone(handle.session());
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
        fx.external_write("a.md", "alpha disk again\nbeta\n");
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), overwrite)
            .await
            .expect("the overwrite ended")
            .unwrap();
        let last_conflict = drain(&mut frames)
            .into_iter()
            .rev()
            .find(|frame| frame["type"] == "conflict")
            .map(|frame| frame["active"] == true);
        assert_eq!(
            (
                resolution,
                handle.session().http_read_view().disk_conflicted,
                last_conflict,
                record_on_disk(&fx, "a.md"),
                fx.workspace.read_text("a.md").unwrap(),
            ),
            (
                Resolution::Failed,
                true,
                Some(true),
                "conflicted alpha local\nbeta\n".to_string(),
                "alpha disk again\nbeta\n".to_string(),
            ),
            "(resolution, conflicted, the pages' last conflict word, the record, the file) after \
             an overwrite that met a newer disk write"
        );
    }

    /// An edit pushed while an overwrite's write is under way, which then
    /// fails, is in the conflict the session holds again: the conflict and
    /// the record name the session's version, so the record loads.
    #[tokio::test]
    async fn an_edit_during_a_failed_overwrite_leaves_a_conflict_its_record_can_load() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (handle, _frames) = conflicted_then_changed_again(&fx).await;
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_write(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let overwrite = {
            let session = Arc::clone(handle.session());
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
        let version = handle.session().lock_state().version;
        handle
            .push(
                Ok(&fx.workspace),
                version,
                None,
                vec![update("c1", json!([17, [0, "pushed", ""]]))],
            )
            .await
            .expect("a push while the overwrite writes");
        handle.session().test_fail_after_preflight();
        let _ = release.send(());
        let resolution = tokio::time::timeout(Duration::from_secs(10), overwrite)
            .await
            .expect("the overwrite ended")
            .expect("overwrite task");
        let (version, conflict_version) = {
            let st = handle.session().lock_state();
            let conflict_version = match &st.session_state {
                SessionState::Conflicted(conflict) => Some(conflict.authority_version),
                _ => None,
            };
            (st.version, conflict_version)
        };
        // The failure the seam made left a directory at the path; the file
        // is put back as the other writer left it before the record loads.
        std::fs::remove_dir(fx.root.path().join("a.md")).expect("the seam's directory");
        fx.workspace
            .write_text("a.md", "alpha disk\nbeta\n")
            .unwrap();
        let record = match recovery::read(&fx.workspace, RecoveryKind::Document, "a.md") {
            Ok(recovery::Stored::Record(record)) => Some(record),
            _ => None,
        };
        let loads = record.is_some_and(|record| {
            DocSession::from_recovery(
                "a.md",
                Some((
                    fx.workspace.read_text("a.md").unwrap(),
                    fx.workspace.stat("a.md").unwrap(),
                )),
                None,
                record,
            )
            .is_ok()
        });
        assert_eq!(
            (resolution, conflict_version, loads),
            (Resolution::Failed, Some(version), true),
            "(resolution, the conflict's version, the record loads) after an edit during a \
             failed overwrite"
        );
    }

    #[tokio::test]
    async fn reconcile_ignores_own_flush_echo() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        let version_before = ha.session().lock_state().version;

        // The watcher event our own flush produced: token matches,
        // nothing happens.
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().lock_state().version, version_before);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn reconcile_merges_external_writes_as_disk_updates() {
        let fx = fixture(&[("a.md", "hello world")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        // An agent appends to the file behind the server's back.
        std::fs::write(fx.root.path().join("a.md"), "hello world\nagent line\n").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        let (text, token) = ha.session().authority_view();
        assert_eq!(text, "hello world\nagent line\n");
        assert!(token.is_some(), "disk token adopted");
        let st = ha.session().lock_state();
        assert_eq!(st.version, 1);
        assert!(!st.session_state.is_dirty(), "authority equals disk: clean");
        drop(st);
        for rx in [&mut rxa, &mut rxb] {
            let frames = drain(rx);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["type"], "updates");
            assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        }
    }

    #[tokio::test]
    async fn reconcile_adopts_token_silently_on_equal_content() {
        let fx = fixture(&[("a.md", "same")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Rewrite the identical bytes: mtime changes, content does not.
        std::fs::write(fx.root.path().join("a.md"), "same").unwrap();
        let disk_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        reconcile_session(ha.session(), &fx.workspace).await;

        let st = ha.session().lock_state();
        assert_eq!(st.version, 0, "no synthetic update for equal content");
        assert_eq!(st.flushed_mtime_ns, disk_token, "token adopted");
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0, "silent adoption");
    }

    #[tokio::test]
    async fn removed_file_stops_flushing_and_never_resurrects() {
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "a.md",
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
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "removed");
        {
            let st = ha.session().lock_state();
            assert_eq!(st.flushed_mtime_ns, None);
            assert!(!st.session_state.is_dirty(), "flush clock stopped");
        }
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.workspace.exists("a.md"),
            "a deliberate delete is not resurrected"
        );

        // Nor does the next client edit: the session refuses it and stays
        // removed, and no flush writes the file again.
        let err = ha
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([[7], [0, "fresh"]]))],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::Removed), "{err:?}");
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.workspace.exists("a.md"),
            "an edit does not bring the file back"
        );
        assert!(ha.session().is_removed());
    }

    /// A file that comes back after its session turned removed, holding the
    /// bytes of that session's last flush (Save here of the page's own text,
    /// a checkout of the last commit), is the person's file, not an echo of
    /// the session's own write: the session folds back to clean over it, so
    /// it serves reads and takes writes again and a page that attaches hears
    /// no `removed`, however long after.
    #[tokio::test]
    async fn a_file_recreated_with_its_last_flushs_bytes_brings_a_removed_session_back() {
        let fx = fixture(&[("a.md", "base\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([5, [0, "more", ""]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let flushed = fx.workspace.read_text("a.md").unwrap();
        assert_eq!(flushed, "base\nmore\n");

        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        let event =
            |kind| WatchEvent::file(kind, "a.md", chan_workspace::WorkspaceGeneration::default());
        fx.registry
            .reconcile_event(&fx.workspace, event(WatchKind::Removed))
            .await;
        backdate_pending_removal(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(ha.session().is_removed(), "fixture: the removal is held");

        std::fs::write(fx.root.path().join("a.md"), &flushed).unwrap();
        fx.registry
            .reconcile_event(&fx.workspace, event(WatchKind::Created))
            .await;
        // Every later look at the file, the flusher's included.
        fx.registry.reconcile_all(&fx.workspace).await;
        fx.registry.reconcile_pending(&fx.workspace).await;

        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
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

    /// A flush whose caller is gone while its write runs (a request dropped,
    /// a socket task or a flusher aborted at a grace's end) still leaves the
    /// session knowing what it wrote: the token, the baseline and the echo
    /// of that write, and its dirty mark cleared. The next edit then flushes
    /// over that write as over any of its own. Taken in by no one, the write
    /// is a stranger's to the session, and the next edit's flush meets it as
    /// an external edit and merges against a baseline the file has moved
    /// past: here that merge undoes the page's revert of line one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_whose_caller_is_dropped_mid_write_still_takes_in_its_write() {
        let fx = fixture(&[("a.md", "alpha\nbeta\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        let session = Arc::clone(ha.session());
        session
            .apply_replace("writer", "alpha-http\nbeta\n")
            .unwrap();
        let (held, gate) = HeldWrite::new();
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
            io_free(&session.io_lock).await,
            "the write's job let go of the io lock"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "alpha-http\nbeta\n",
            "fixture: the write landed"
        );
        let taken_in = {
            let st = session.lock_state();
            (
                st.session_state.is_dirty(),
                st.flushed_mtime_ns == fx.workspace.stat("a.md").unwrap().mtime_ns,
                st.baseline.content.clone(),
            )
        };

        session
            .apply_replace("writer", "alpha\nbeta-live\n")
            .unwrap();
        settle(&session, &fx.workspace, &fx.self_writes).await;
        assert_eq!(
            (
                held_by_the_job,
                taken_in,
                session.authority_view().0,
                fx.workspace.read_text("a.md").unwrap()
            ),
            (
                true,
                (false, true, "alpha-http\nbeta\n".to_string()),
                "alpha\nbeta-live\n".to_string(),
                "alpha\nbeta-live\n".to_string()
            ),
            "(the io lock held by the write's job once its caller was gone, (dirty, token is the \
             file's, baseline) after the dropped flush, the text, the file)"
        );
    }

    /// A disk fold's and a reload's diff off the state lock run on the
    /// blocking pool with the session's io lock owned by their job, as a
    /// flush's write is: a caller gone while the job runs (a reconciler or a
    /// request's task aborted) leaves the lock held until the job ends, and
    /// the session as it was, since only the caller commits what the job
    /// planned. The next fold then takes the file's text as any fold does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_off_lock_diff_whose_caller_is_dropped_keeps_the_io_lock_until_its_job_ends() {
        let mut seen = Vec::new();
        for reload in [false, true] {
            let fx = fixture(&[("a.md", "one\ntwo\nthree\n")]);
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            drain(&mut rxa);
            let session = Arc::clone(ha.session());
            fx.external_write("a.md", "one\nTWO\nthree\n");
            let (held, gate) = HeldWrite::new();
            session.test_hold_in_next_off_lock_job(gate);
            let diffing = {
                let (session, workspace) = (Arc::clone(&session), Arc::clone(&fx.workspace));
                tokio::spawn(async move {
                    if reload {
                        session
                            .reload_from_disk(&workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                            .await;
                    } else {
                        reconcile_session(&session, &workspace).await;
                    }
                })
            };
            assert!(held.entered(), "fixture: the diff's job reached its gate");
            diffing.abort();
            let _ = diffing.await;
            let held_by_the_job = session.io_lock.try_lock().is_err();
            let text_meanwhile = session.authority_view().0;
            assert!(held.release_and_end(), "the diff's job ended");
            let let_go = io_free(&session.io_lock).await;
            reconcile_session(&session, &fx.workspace).await;
            seen.push((
                reload,
                held_by_the_job,
                text_meanwhile,
                let_go,
                session.authority_view().0,
            ));
        }
        let after = |reload| {
            (
                reload,
                true,
                "one\ntwo\nthree\n".to_string(),
                true,
                "one\nTWO\nthree\n".to_string(),
            )
        };
        assert_eq!(
            seen,
            vec![after(false), after(true)],
            "(a reload, the io lock held by the diff's job once its caller was gone, the text \
             then, the lock let go once the job ended, the text after the next fold)"
        );
    }

    #[tokio::test]
    async fn flush_echo_removed_event_is_not_a_removal() {
        let fx = fixture(&[("a.md", "ab")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, "c"]]))],
        )
        .await
        .unwrap();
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
                    "a.md",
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
        let fx = fixture(&[("a.md", "x")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        std::fs::rename(fx.root.path().join("a.md"), fx.root.path().join("b.md")).unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::rename(
                    Some("a.md".into()),
                    Some("b.md".into()),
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
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "removed");
        assert!(ha.session().lock_state().flushed_mtime_ns.is_none());
    }

    #[tokio::test]
    async fn lagged_watch_reconciles_every_live_session() {
        let fx = fixture(&[("a.md", "one"), ("b.md", "two")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "b.md", "w1", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        std::fs::write(fx.root.path().join("a.md"), "one CHANGED").unwrap();
        fx.registry.reconcile_all(&fx.workspace).await;

        assert_eq!(ha.session().authority_view().0, "one CHANGED");
        assert_eq!(hb.session().authority_view().0, "two");
        assert_eq!(drain(&mut rxa).len(), 1, "merged session heard the update");
        assert_eq!(drain(&mut rxb).len(), 0, "untouched session stays silent");
    }

    #[tokio::test]
    async fn flush_cas_conflict_on_a_matching_token_reads_the_disk_back() {
        // An mtime-preserving external rewrite: the bytes diverge, the
        // timestamp stays on the session's token. `write_text_if_unchanged`
        // still refuses (that is what `expected_disk` is for), and the
        // reconcile that answers the refusal must read the disk back rather
        // than see a matching token, read nothing, and return -- which would
        // make attempt 1 replay the identical rejected job. `scene_sessions`
        // guards the same case by reading the disk and comparing bytes.
        let fx = fixture(&[("a.md", "seed\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // Flush once: only a committed write leaves a verbatim baseline, and
        // only a verbatim baseline is offered as `expected_disk`. The attach
        // seed is newline-normalised, so it never is.
        ha.session()
            .apply_replace("c1", "one\ntwo\nthree\n")
            .expect("seed the flushed baseline");
        backdate_dirty(ha.session());
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        drain(&mut rxa);
        let token = ha
            .session()
            .lock_state()
            .flushed_mtime_ns
            .expect("the flush stamps a token");

        fx.external_write_keeping_mtime("a.md", "one\ntwo\nEXTERNAL\n", token);
        ha.session()
            .apply_replace("c1", "ONE\ntwo\nthree\n")
            .expect("local edit");
        drain(&mut rxa);
        backdate_dirty(ha.session());

        let settled = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;
        assert!(!settled, "the CAS refuses while the disk diverges");
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "one\ntwo\nEXTERNAL\n",
            "the refused write must not have landed",
        );
        {
            let st = ha.session().lock_state();
            assert!(
                st.session_state.content_observation().is_some(),
                "the conflict must park an observation, not replay the job",
            );
            assert_eq!(
                st.flush_failures, 0,
                "the retry stops at the deferral; a second attempt would \
                 have fanned a failure",
            );
        }

        // The observation holds: the divergence reconciles through the
        // ordinary three-way merge, which here is clean (the two edits
        // touch different lines).
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "ONE\ntwo\nEXTERNAL\n",
            "the external line and the local line both survive",
        );

        // And the session is flushable again: the merged authority commits.
        backdate_dirty(ha.session());
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "ONE\ntwo\nEXTERNAL\n"
        );
    }

    #[tokio::test]
    async fn flush_cas_conflict_enters_conflicted_after_corroboration() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([4, [0, " typed"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);

        // Stale the session token: an external write bumps the mtime.
        std::fs::write(fx.root.path().join("a.md"), "external").unwrap();
        backdate_dirty(ha.session());
        let settled = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;

        // The conflict defers to corroboration: nothing merged yet, no
        // failure fanned, the divergent observation parked.
        assert!(!settled, "deferred fold-in is not a settled flush");
        assert!(
            !fx.self_writes.should_suppress("a.md"),
            "the CAS-conflict arm must cancel its reservation"
        );
        assert_eq!(ha.session().authority_view().0, "base typed");
        assert_eq!(drain(&mut rxa).len(), 0, "no fan while parked");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.content_observation().is_some());
            assert_eq!(st.flush_failures, 0, "a deferral is not a failure");
        }

        // The observation holds: the three-way merge proves the edits
        // overlap, keeps both sides, and pauses flush.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "base typed");
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "external");
        let st = ha.session().lock_state();
        let SessionState::Conflicted(conflict) = &st.session_state else {
            panic!("corroborated divergence must enter Conflicted");
        };
        assert_eq!(conflict.disk_version, content_hash("external"));
        drop(st);
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "no actor silently wins; the conflict fans");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
    }

    #[tokio::test]
    async fn close_all_flushes_fans_closed_and_empties_the_registry() {
        let fx = fixture(&[("a.md", ""), ("b.md", "clean")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (hb, mut rxb) = attach(&fx, "b.md", "w1", None).await;
        drain(&mut rxa);
        drain(&mut rxb);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([[0, "dirty"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);

        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await;

        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "dirty");
        let a_frames = drain(&mut rxa);
        assert_eq!(a_frames.last().unwrap()["type"], "closed");
        assert_eq!(a_frames.last().unwrap()["reason"], "reset");
        assert_eq!(drain(&mut rxb).last().unwrap()["type"], "closed");
        assert_eq!(fx.registry.lock_sessions().len(), 0);
        assert!(matches!(
            ha.push(Ok(&fx.workspace), 1, None, vec![update("c1", json!([5]))])
                .await,
            Err(PushError::Closed)
        ));
        assert!(matches!(
            hb.push(Ok(&fx.workspace), 0, None, vec![update("c1", json!([5]))])
                .await,
            Err(PushError::Closed)
        ));
    }

    #[tokio::test]
    async fn http_replace_fans_and_marks_dirty() {
        let fx = fixture(&[("a.md", "old")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        ha.session().apply_replace("$http", "new body").unwrap();
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "updates");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$http");
        let st = ha.session().lock_state();
        assert_eq!(st.text, "new body");
        assert_eq!(st.version, 1);
        assert!(st.session_state.is_dirty(), "PUT divert flushes explicitly");
        drop(st);

        // Equal content is a no-op.
        ha.session().apply_replace("$http", "new body").unwrap();
        assert_eq!(drain(&mut rxa).len(), 0);
        assert_eq!(ha.session().lock_state().version, 1);

        // The divert-side size gate holds here too.
        let too_big = "x".repeat(TEXT_WRITE_LIMIT as usize + 1);
        assert!(matches!(
            ha.session().apply_replace("$http", &too_big),
            Err(ApplyError::DocTooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn legacy_oversize_session_can_shrink_within_its_semantic_budget() {
        let fx = fixture(&[]);
        let legacy = "x".repeat(3 * 1024 * 1024);
        std::fs::write(fx.root.path().join("legacy.txt"), &legacy).unwrap();
        let (ha, mut rx) = attach(&fx, "legacy.txt", "w1", None).await;
        drain(&mut rx);

        let smaller = "y".repeat(5 * 1024 * 1024 / 2);
        ha.session().apply_replace("$http", &smaller).unwrap();

        assert_eq!(ha.session().authority_view().0.len(), smaller.len());
    }

    #[tokio::test]
    async fn post_preflight_write_failure_cancels_suppression() {
        let fx = fixture(&[("a.md", "x")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([1, [0, "y"]]))],
        )
        .await
        .unwrap();

        // The strict preflight succeeds, then the hook replaces the
        // target with a directory inside the blocking write task.
        ha.session().test_fail_after_preflight();
        let ok = flush_session(ha.session(), &fx.workspace, &fx.self_writes).await;
        assert!(
            !fx.self_writes.should_suppress("a.md"),
            "a post-preflight failure must cancel watcher suppression"
        );
        assert!(!ok, "failed write must report false");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "content stays dirty in memory");
        }
        assert!(fx.root.path().join("a.md").is_dir());

        // Restore the disk side and its CAS token; the retained
        // authority then commits normally.
        std::fs::remove_dir(fx.root.path().join("a.md")).unwrap();
        fx.external_write("a.md", "x");
        ha.session().lock_state().flushed_mtime_ns = fx.workspace.stat("a.md").unwrap().mtime_ns;
        assert!(flush_session(ha.session(), &fx.workspace, &fx.self_writes).await);
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "xy");
    }

    #[tokio::test]
    async fn crlf_seed_normalizes_to_lf_without_proactive_flush() {
        let fx = fixture(&[("a.md", "a\r\nb\rc")]);
        let disk_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;

        let frames = drain(&mut rxa);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["doc"], "a\nb\nc", "authority text is pure LF");
        assert_eq!(frames[0]["dirty"], false);
        {
            let st = ha.session().lock_state();
            assert!(!st.session_state.is_dirty(), "normalization is not an edit");
            assert_eq!(st.flushed_mtime_ns, disk_token, "CRLF file's token adopted");
            assert_eq!(st.len16, 5);
        }

        // No proactive flush: the disk keeps its CRLF bytes until a
        // real edit lands.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "a\r\nb\rc");
    }

    #[tokio::test]
    async fn crlf_disk_merge_converges_clients_on_lf() {
        let fx = fixture(&[("a.md", "one\ntwo")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        std::fs::write(fx.root.path().join("a.md"), "one\r\ntwo\r\nthree\r\n").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        assert_eq!(ha.session().authority_view().0, "one\ntwo\nthree\n");
        for rx in [&mut rxa, &mut rxb] {
            let frames = drain(rx);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
        }

        // Rewriting the same CRLF bytes bumps only the mtime: after
        // normalization the content is equal, so the token is adopted
        // silently and no synthetic update fans.
        std::fs::write(fx.root.path().join("a.md"), "one\r\ntwo\r\nthree\r\n").unwrap();
        let new_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        let version_before = ha.session().lock_state().version;
        reconcile_session(ha.session(), &fx.workspace).await;
        let st = ha.session().lock_state();
        assert_eq!(st.version, version_before);
        assert_eq!(st.flushed_mtime_ns, new_token);
        drop(st);
        assert_eq!(drain(&mut rxa).len(), 0);
    }

    #[tokio::test]
    async fn a_crlf_fold_in_does_not_wedge_every_later_flush() {
        let fx = fixture(&[("a.md", "one\r\ntwo\r\n")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;

        // An external tool rewrites the file, still CRLF. The reconciler
        // folds it in and re-stamps the durable baseline, which holds the
        // LF-normalized text rather than the file's own bytes.
        fx.external_write("a.md", "one\r\ntwo\r\nthree\r\n");
        reconcile_session(ha.session(), &fx.workspace).await;

        // The user types. A baseline stamped verbatim over that folded
        // text offers itself as the CAS expectation on a matching mtime,
        // `disk_still_holds` compares it against the raw CRLF bytes, and
        // the refused write replays on every flush tick forever: the edit
        // never lands, the clients keep a flush-error banner, and the
        // dirty session is never reaped.
        let (version, len16) = {
            let st = ha.session().lock_state();
            (st.version, st.len16)
        };
        ha.push(
            Ok(&fx.workspace),
            version,
            None,
            vec![update("c1", json!([len16, [0, "!"]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        for _ in 0..3 {
            fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        }

        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "one\ntwo\nthree\n!",
            "the edit lands, and the first save converts the file to LF"
        );
        assert_eq!(
            ha.session().lock_state().flush_failures,
            0,
            "no tick refused the write"
        );
    }

    #[tokio::test]
    async fn first_edit_after_crlf_seed_flushes_lf_to_disk() {
        let fx = fixture(&[("a.md", "l1\r\nl2")]);
        let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;

        // Seeded doc is "l1\nl2" (5 units); append "!".
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([5, [0, "!"]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;

        let on_disk = fx.workspace.read_text("a.md").unwrap();
        assert_eq!(
            on_disk, "l1\nl2!",
            "LF conversion lands with the first save"
        );
        assert!(!on_disk.contains('\r'));
    }

    #[tokio::test]
    async fn attach_rejects_invalid_and_missing_paths() {
        let fx = fixture(&[]);
        for path in ["../escape.md", "no-such.md"] {
            let err = fx
                .registry
                .attach(&fx.workspace, path, "w1", None)
                .await
                .err();
            assert!(err.is_some(), "attach must fail for {path}");
        }
        assert_eq!(fx.registry.lock_sessions().len(), 0);
    }

    // ---- untrusted-filesystem reconcile guards. A filesystem can lie
    // about a just-flushed write (Google-Drive FUSE clients re-stamp
    // mtime when the upload commits and serve stale or empty
    // read-after-write); these tests hold that no such lie blanks a
    // session, reverts confirmed edits, or discards dirty ones.

    #[tokio::test]
    async fn empty_read_after_flush_is_refused_and_disk_restored() {
        // Seed 16 UTF-16 units: "# plan\nline one\n".
        let fx = fixture(&[("a.md", "# plan\nline one\n")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
        drain(&mut rxa);
        drain(&mut rxb);

        // The user types; the edit is confirmed and flushed. Disk is good.
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([16, [0, "typed"]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        drain(&mut rxb);
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "# plan\nline one\ntyped"
        );

        // The user keeps typing: an unflushed (dirty) edit lands.
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([21, [0, " more"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);
        drain(&mut rxb);
        assert!(ha.session().lock_state().session_state.is_dirty());

        // The watcher echo of OUR OWN flush comes back with a re-stamped
        // mtime, and the read-after-write returns the upload placeholder:
        // EMPTY content. Through the Workspace API this is
        // indistinguishable from truncating the file behind the server's
        // back.
        std::fs::write(fx.root.path().join("a.md"), "").unwrap();
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        // Refused: the authority keeps every confirmed and dirty edit,
        // no client hears a $disk update, and the observation parks as
        // pending with the token adopted.
        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "# plan\nline one\ntyped more");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "dirty edit survives");
            assert!(
                st.session_state.content_observation().is_some(),
                "observation parked"
            );
        }
        for rx in [&mut rxa, &mut rxb] {
            assert_eq!(drain(rx).len(), 0, "no $disk fan for the refusal");
        }

        // The adopted token lets the next flush CAS-write the authority
        // back over the suspect empty file: the live session wins.
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "# plan\nline one\ntyped more"
        );
        // The restore's echo clears the pending observation.
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .content_observation()
            .is_none());
    }

    #[tokio::test]
    async fn stale_prewrite_read_is_recognized_as_own_echo() {
        let fx = fixture(&[("a.md", "v1")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.session().lock_state().disk_echo.test_freeze_at_seed();

        // Typed + confirmed + flushed: disk has "v1 typed".
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([2, [0, " typed"]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "v1 typed");

        // The flush's own echo arrives with a re-stamped mtime and the
        // read serves the PRE-write content: bytes this session itself
        // adopted at seed time, still in the echo ring.
        std::fs::write(fx.root.path().join("a.md"), "v1").unwrap();
        let stale_token = fx.workspace.stat("a.md").unwrap().mtime_ns;
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;

        // The authority keeps the flushed edit; no client hears a $disk
        // revert; the observed token is adopted so CAS writes stay
        // viable against whatever identity the fs reports.
        let (text, token) = ha.session().authority_view();
        assert_eq!(text, "v1 typed", "flushed edit survives the stale read");
        assert_eq!(token, stale_token, "token adopted from the observation");
        assert_eq!(drain(&mut rxa).len(), 0, "no $disk fan");
        assert!(!ha.session().lock_state().session_state.is_dirty());
    }

    #[tokio::test]
    async fn external_restore_folds_after_echo_ttl() {
        let fx = fixture(&[("a.md", "v1")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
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
            .note_written(content_hash("v1"));

        std::fs::write(fx.root.path().join("a.md"), "v2").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "v2");
        drain(&mut rxa);

        std::fs::write(fx.root.path().join("a.md"), "v1").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "v2",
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
        assert_eq!(ha.session().authority_view().0, "v1");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn external_restore_of_adopted_content_converges_at_watcher_speed() {
        // `# Hello` -> `# Hello world` -> `# Hello`, the shape every
        // undo, revert and `git checkout` takes, and the one agents hit
        // when they edit through the filesystem instead of the MCP
        // server. The restore matches bytes this session adopted
        // moments earlier; holding those for the write window left the
        // editor stale for the better part of a minute.
        let fx = fixture(&[("a.md", "# Hello")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        // Production asymmetry, compressed: a wide window for bytes we
        // wrote, a burst-scale one for bytes we merely read. Re-seed
        // the attach hash so the ring matches a freshly opened tab.
        {
            let mut st = ha.session().lock_state();
            st.disk_echo =
                DiskEchoRing::with_ttls(Duration::from_secs(60), Duration::from_millis(20));
            st.disk_echo.note_adopted(content_hash("# Hello"));
        }

        std::fs::write(fx.root.path().join("a.md"), "# Hello world").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "# Hello world");
        drain(&mut rxa);

        ha.session().test_age_disk_echo(Duration::from_millis(40));
        std::fs::write(fx.root.path().join("a.md"), "# Hello").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "# Hello",
            "an adopted-content restore folds without waiting out the write window"
        );
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn truncation_on_a_never_flushed_session_needs_only_corroboration() {
        // A session that has never written has no in-flight upload
        // to blame an empty read on, so corroboration is the only
        // guard it needs (the attach seed alone must not make the
        // ring look busy). No TTL override here on purpose: the
        // production windows must already allow this.
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        std::fs::write(fx.root.path().join("a.md"), "").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(
            ha.session().authority_view().0,
            "content",
            "an uncorroborated empty read still parks"
        );
        assert_eq!(
            drain(&mut rxa).len(),
            0,
            "nothing fanned before corroboration"
        );

        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn stale_token_echo_never_reverts_midflight_typing() {
        // A reconcile that observes the disk while the flush's token
        // commit is still pending (the io_lock serializes the real
        // tasks; this simulates the pre-commit token state directly)
        // must recognize the flushed bytes as its own via the echo
        // ring, not revert the keystrokes that landed mid-flush.
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        let pre_flush_token = ha.session().lock_state().flushed_mtime_ns;

        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([4, [0, " one"]]))],
        )
        .await
        .unwrap();
        backdate_dirty(ha.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drain(&mut rxa);

        // Typing lands right after the write hit the disk.
        ha.push(
            Ok(&fx.workspace),
            1,
            None,
            vec![update("c1", json!([8, [0, " two"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);
        ha.session().lock_state().flushed_mtime_ns = pre_flush_token;

        reconcile_session(ha.session(), &fx.workspace).await;

        // The mid-flight keystrokes survive, stay dirty (they still
        // need their own flush), and no $disk revert is fanned.
        let (text, _) = ha.session().authority_view();
        assert_eq!(text, "base one two");
        {
            let st = ha.session().lock_state();
            assert!(st.session_state.is_dirty(), "unflushed typing stays dirty");
        }
        assert_eq!(drain(&mut rxa).len(), 0, "no $disk fan");
    }

    #[tokio::test]
    async fn external_edit_into_dirty_session_does_not_discard_authority() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([4, [0, " typed"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);
        assert!(ha.session().lock_state().session_state.is_dirty());

        // A genuine external edit lands while the session is dirty:
        // not our bytes, so it must corroborate before folding in.
        std::fs::write(fx.root.path().join("a.md"), "external").unwrap();
        ha.session().lock_state().flushed_mtime_ns = None;
        fx.registry
            .reconcile_event(
                &fx.workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        assert_eq!(ha.session().authority_view().0, "base typed");
        assert_eq!(drain(&mut rxa).len(), 0, "first observation only parks");

        // The observation holds. The merge proves this overlap and
        // retains the local authority for explicit resolution; disk
        // must never silently win, and the conflict fans loudly.
        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "base typed");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1, "no actor silently wins; the conflict fans");
        assert_eq!(frames[0]["type"], "conflict");
        assert_eq!(frames[0]["active"], true);
    }

    #[tokio::test]
    async fn changing_disk_under_corroboration_restarts_the_clock() {
        let fx = fixture(&[("a.md", "base")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        ha.push(
            Ok(&fx.workspace),
            0,
            None,
            vec![update("c1", json!([4, [0, "!"]]))],
        )
        .await
        .unwrap();
        drain(&mut rxa);

        // First divergent observation parks; the disk then changes
        // AGAIN before the re-check: the fresh observation replaces the
        // pending one instead of corroborating it.
        std::fs::write(fx.root.path().join("a.md"), "flicker one").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        backdate_pending_fold(ha.session());
        std::fs::write(fx.root.path().join("a.md"), "flicker two").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "base!");
        assert_eq!(drain(&mut rxa).len(), 0, "unstable disk never folds");
    }

    #[tokio::test]
    async fn honest_truncation_folds_once_guards_lapse() {
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);
        // Expire the seed entry so the ring reads as stale history, the
        // state after a minute of idling.
        ha.session().test_set_disk_echo_ttl(Duration::from_nanos(1));

        // A clean session, no recent self-writes: an external truncation
        // is suspicious only until corroborated.
        std::fs::write(fx.root.path().join("a.md"), "").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "content");
        assert_eq!(drain(&mut rxa).len(), 0, "first observation parks");

        backdate_pending_fold(ha.session());
        fx.registry.reconcile_pending(&fx.workspace).await;
        assert_eq!(ha.session().authority_view().0, "");
        let frames = drain(&mut rxa);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["updates"][0]["clientID"], "$disk");
    }

    #[tokio::test]
    async fn transient_absence_does_not_fan_removed() {
        let fx = fixture(&[("a.md", "content")]);
        let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut rxa);

        // A non-atomic replace vanishes the path for one observation;
        // it is back before the corroborating re-check.
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert_eq!(drain(&mut rxa).len(), 0, "absence only parks");
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_some());

        std::fs::write(fx.root.path().join("a.md"), "content").unwrap();
        reconcile_session(ha.session(), &fx.workspace).await;
        assert!(ha
            .session()
            .lock_state()
            .session_state
            .removal_observation()
            .is_none());
        // The re-appeared file reconciles as equal content (or an echo);
        // either way no removed frame was ever fanned.
        for f in drain(&mut rxa) {
            assert_ne!(f["type"], "removed");
        }
    }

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
                Arc::new(DocRegistry::new()),
                cell,
                Arc::new(SelfWrites::new()),
                stopped,
                None,
            );
            stop
        });
        assert!(
            free,
            "the document flusher's tick waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[test]
    fn the_flusher_told_to_stop_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (stop, stopped) = watch::channel(false);
            let _flusher = spawn_flusher(
                Arc::new(DocRegistry::new()),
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
            "the document flusher told to stop waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[test]
    fn the_reconciler_leaves_its_worker_free_while_the_cell_is_held() {
        let free = held_cell::worker_stays_free(|cell| {
            let (events, _) = broadcast::channel(16);
            let (stop, stopped) = watch::channel(false);
            let _reconciler = spawn_reconciler(
                Arc::new(DocRegistry::new()),
                cell,
                events.subscribe(),
                stopped,
            );
            events
                .send(modified("a.md"))
                .expect("the reconciler listens");
            (events, stop)
        });
        assert!(
            free,
            "the document reconciler waited for a held workspace cell on its runtime's only worker"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_event_met_by_a_held_cell_is_reconciled_once_the_cell_is_let_go() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        let (events, _) = broadcast::channel(16);
        let (_stop, stopped) = watch::channel(false);
        let cell = held_cell::cell_of(&fx.workspace);
        let _reconciler = spawn_reconciler(
            fx.registry.clone(),
            cell.clone(),
            events.subscribe(),
            stopped,
        );
        fx.external_write("a.md", "hello\nfrom outside\n");

        let met = held_cell::while_held(&cell, || {
            events
                .send(modified("a.md"))
                .expect("the reconciler listens");
            // No value is queued once the reconciler, the only receiver, has
            // taken it. It takes one event at a time and looks into the cell
            // for each before it takes the next, so once it has taken a
            // second it has met the held cell with the first. The second
            // names a path with no session: only the reconcile owed to the
            // first can fold the outside write in.
            let took_the_first = held_cell::within(held_cell::MUST_HAPPEN, || events.is_empty());
            events
                .send(modified("no-session.md"))
                .expect("the reconciler listens");
            took_the_first && held_cell::within(held_cell::MUST_HAPPEN, || events.is_empty())
        });
        assert!(met, "the reconciler never took its events");

        let reconciled = held_cell::within(held_cell::MUST_HAPPEN, || {
            ha.session().authority_view().0 == "hello\nfrom outside\n"
        });
        assert!(
            reconciled,
            "an event that met a held workspace cell was never reconciled: the session reads {:?}",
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
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        ha.session().apply_replace("writer", "unflushed").unwrap();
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
            "the document flusher told to stop never ended once the cell was let go"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "unflushed",
            "the flusher told to stop left an edit unflushed beside a hold that ended busy"
        );
        assert!(
            fx.registry.get("a.md").is_none(),
            "the flusher told to stop left a session open"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flusher_told_to_stop_flushes_once_a_held_cell_is_let_go() {
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        ha.session().apply_replace("writer", "unflushed").unwrap();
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
            "the document flusher told to stop never ended"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "unflushed",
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
        let fx = fixture(&[("a.md", "hello")]);
        let (ha, _frames) = attach(&fx, "a.md", "w1", None).await;
        ha.session().apply_replace("writer", "unflushed").unwrap();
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
            "the document flusher told to stop ended by itself beside a cell still held"
        );

        flusher.abort();
        let ended = flusher.await;
        assert!(
            ended.is_err_and(|error| error.is_cancelled()),
            "the document flusher did not end as an aborted task"
        );
        assert!(
            matches!(read_cell(&cell), CellRead::Held),
            "the cell was let go before the flusher ended"
        );
        assert!(
            fx.registry.get("a.md").is_some(),
            "the flusher's session is gone, though nothing has flushed it"
        );
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "hello",
            "an aborted flusher flushed its session"
        );
        drop(hold);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_look_of_a_stopped_flusher_says_once_that_the_cell_is_still_held() {
        let fx = fixture(&[]);
        let cell = held_cell::cell_of(&fx.workspace);
        let warn_after = Duration::from_millis(200);
        let said = Arc::new(Mutex::new(Vec::new()));

        let looking = held_cell::while_held(&cell, || {
            let started = Instant::now();
            let looking = tokio::spawn({
                let cell = cell.clone();
                let said = said.clone();
                async move {
                    read_cell_once_let_go(&cell, warn_after, || {
                        said.lock().unwrap().push(started.elapsed());
                    })
                    .await
                }
            });
            assert!(
                held_cell::within(held_cell::MUST_HAPPEN, || !said.lock().unwrap().is_empty()),
                "the look never said that the cell was still held"
            );
            // Four more looks, none of which may say it again.
            std::thread::sleep(CELL_RETRY * 4);
            looking
        });

        let workspace = looking
            .await
            .expect("the look ends once the cell is let go");
        assert!(
            workspace.is_some_and(|workspace| Arc::ptr_eq(&workspace, &fx.workspace)),
            "the look ended without the workspace of the cell that was let go"
        );
        let said = said.lock().unwrap();
        assert_eq!(
            said.len(),
            1,
            "the look said more than once that the cell was still held: {said:?}"
        );
        assert!(
            said[0] >= warn_after,
            "the look said after {:?} that the cell was still held, before {warn_after:?}",
            said[0]
        );
    }

    // ---- after a restart --------------------------------------------------
    //
    // A restart is a fresh registry over the same workspace with nothing of
    // the old one flushed or closed, which is what a process that ends
    // without its shutdown leaves, and that loads the records the workspace
    // holds, as the open of the workspace does before it serves a request.

    /// Attach to `path` through a registry built after a restart, and the
    /// first frame of the answer.
    async fn attach_after_restart(
        fx: &Fixture,
        path: &str,
        resume: Option<Resume<'_>>,
    ) -> (DocAttachHandle, Value) {
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let mut handle = restarted
            .attach(&fx.workspace, path, "w-after", resume)
            .await
            .expect("attach after the restart");
        let mut frames = handle.take_frames();
        let answer = drain(&mut frames)
            .into_iter()
            .next()
            .expect("an answer to the attach");
        (handle, answer)
    }

    /// What a crash leaves at this instant: a fixture over a plain recursive
    /// copy of `fx`'s workspace tree and its editor-session store, with a
    /// registry of its own.
    fn crashed_copy(fx: &Fixture) -> Fixture {
        let copy = fixture(&[]);
        pair_load::copy_tree(fx.root.path(), copy.root.path());
        pair_load::copy_tree(
            &fx.workspace.paths().editor_sessions,
            &copy.workspace.paths().editor_sessions,
        );
        copy
    }

    /// The text the first attach of `path` in `fx` is served.
    async fn served(fx: &Fixture, path: &str) -> (DocAttachHandle, Value) {
        let (handle, mut frames) = attach(fx, path, "w-after", None).await;
        let doc = drain(&mut frames)
            .into_iter()
            .next()
            .map_or(Value::Null, |answer| answer["doc"].clone());
        (handle, doc)
    }

    /// A push answered `push-ok` is in the editor-session store before the
    /// answer, so a load over a copy taken right after it serves the edit.
    /// A push to the session that load built is recorded too, without
    /// extending or replacing the journal the load found, and a second copy
    /// serves both.
    #[tokio::test]
    async fn an_acknowledged_push_is_served_by_the_load_after_a_crash() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        for (base, at, text) in [(0, 5, "X"), (1, 6, "Y")] {
            handle
                .push(
                    Ok(&fx.workspace),
                    base,
                    None,
                    vec![update("c1", json!([at, [0, text]]))],
                )
                .await
                .unwrap();
        }
        let acked: Vec<Value> = drain(&mut frames)
            .into_iter()
            .filter(|frame| frame["type"] == "push-ok")
            .collect();
        assert_eq!(
            acked.last().map(|f| f["version"].clone()),
            Some(json!(2)),
            "fixture: both pushes are acknowledged"
        );

        let first = crashed_copy(&fx);
        let (loaded, at_first) = served(&first, "a.md").await;
        assert_eq!(at_first, "helloXY", "the load after the first crash");
        loaded
            .push(
                Ok(&first.workspace),
                2,
                None,
                vec![update("c1", json!([7, [0, "Z"]]))],
            )
            .await
            .unwrap();
        let second = crashed_copy(&first);
        let (_again, at_second) = served(&second, "a.md").await;
        assert_eq!(at_second, "helloXYZ", "the load after the second crash");
    }

    /// A record holds the authority and the baseline, two copies of the
    /// text, and its budget is twelve times the write budget (two copies at
    /// JSON's worst escaping), so a document past half the 2 MiB limit keeps
    /// its record and its edit survives a crash before the disk write.
    #[tokio::test]
    async fn a_document_over_half_the_write_limit_keeps_its_recovery_record() {
        let text = "a".repeat(1_100_000);
        let fx = fixture(&[("big.md", text.as_str())]);
        let (handle, mut frames) = attach(&fx, "big.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([1_100_000, [0, "Y"]]))],
            )
            .await
            .unwrap();
        // The tick writes the record, as it does for a small document.
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let record: Value =
            serde_json::from_slice(&std::fs::read(sidecar_record(&fx, "big.md")).unwrap()).unwrap();
        drop(handle);

        let (_after, answer) = attach_after_restart(&fx, "big.md", None).await;
        let doc = answer["doc"].as_str().unwrap_or("");
        assert_eq!(
            (
                record.get("skipped").is_some(),
                doc.len(),
                doc.ends_with('Y')
            ),
            (false, 1_100_001, true),
            "the record kept {:?}; after the crash the document is {} bytes at version {}",
            record
                .as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>()),
            doc.len(),
            answer["version"]
        );
    }

    /// Every failed disk write is fanned, the first included: an attached
    /// page waiting on its save hears of it at once.
    #[tokio::test]
    async fn the_first_failed_disk_write_tells_every_attached_page() {
        let fx = fixture(&[("a.md", "x")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([1, [0, "y"]]))],
            )
            .await
            .unwrap();
        drain(&mut frames);

        handle.session().test_fail_after_preflight();
        let first = flush_session(handle.session(), &fx.workspace, &fx.self_writes).await;
        let after_first = drain(&mut frames);
        // The target is a directory now, so the next attempt fails too.
        let second = flush_session(handle.session(), &fx.workspace, &fx.self_writes).await;
        let after_second = drain(&mut frames);

        let errors = |frames: &[Value]| {
            frames
                .iter()
                .filter(|frame| frame["type"] == "flush" && frame["error"].is_string())
                .count()
        };
        assert_eq!(
            (first, errors(&after_first), second, errors(&after_second)),
            (false, 1, false, 1),
            "after the first failure: {after_first:?}; after the second: {after_second:?}"
        );
    }

    /// A storage reset or a shutdown flushes each session once, then closes
    /// it. When that write fails the page hears the failure before `closed`,
    /// so it knows the file lacks the text the session confirmed.
    #[tokio::test]
    async fn a_close_whose_only_flush_fails_tells_the_page_before_closed() {
        let fx = fixture(&[("a.md", "x")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([1, [0, "y"]]))],
            )
            .await
            .unwrap();
        drain(&mut frames);

        handle.session().test_fail_after_preflight();
        fx.registry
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
    }

    /// A live session folds a disk edit that does not overlap its own in a
    /// three-way merge
    /// (`nonoverlapping_external_edit_merges_flushes_and_broadcasts_once`).
    /// The object rebuilt from the recovery record after a restart merges
    /// the same two edits the same way.
    #[tokio::test]
    async fn a_recovered_record_merges_a_disk_edit_a_live_session_merges() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, " local"], 12]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        drop(handle);
        // While the server is down another program edits another line.
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");

        let (_after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("alpha local\nbeta\ngamma disk\n"), Some(false)),
            "{answer}"
        );
    }

    // ---- the record lock, the open-time load, flush reports ---------------

    fn record_state(fx: &Fixture, path: &str) -> Option<String> {
        let raw = std::fs::read(sidecar_record(fx, path)).ok()?;
        let record: Value = serde_json::from_slice(&raw).unwrap();
        Some(
            record["lifecycle"]["state"]
                .as_str()
                .unwrap_or("?")
                .to_string(),
        )
    }

    /// Above about 4 MiB of write budget the record's limit is flat: a
    /// session whose record fits it plain, but not with a journal id, an
    /// intent and a conflict at their longest, could write a record it
    /// cannot hold, so `record_fits` refuses it.
    #[test]
    fn record_fits_counts_a_journal_an_intent_and_a_conflict_at_their_longest() {
        struct Count(u64);
        impl std::io::Write for Count {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len() as u64;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let size = |record: &RecoveryRecord| {
            let mut count = Count(0);
            serde_json::to_writer(&mut count, record).unwrap();
            count.0
        };
        let fx = fixture(&[("a.md", "x")]);
        let stat = fx.workspace.stat("a.md").unwrap();
        let session = DocSession::new("a.md", String::new(), &stat);
        let write_budget = 8 * 1024 * 1024;
        let limit = recovery::record_budget(write_budget);
        assert_eq!(limit, recovery::record_budget(2 * write_budget), "flat");

        // The record with both texts empty, a journal id and an intent at
        // their longest and every number too, and no conflict.
        let mut no_conflict = RecoveryRecord::new(
            RecoveryKind::Document,
            "a.md".into(),
            RecoveryAuthority {
                content: String::new(),
                version: u64::MAX,
                write_budget: u64::MAX,
                flushed_mtime_ns: Some(i64::MIN),
            },
            RecoveryBaseline {
                content: String::new(),
                content_hash: u64::MAX,
                mtime_ns: Some(i64::MIN),
                authority_version: u64::MAX,
            },
            RecoveryState::Dirty,
        )
        .with_journal("f".repeat(32));
        no_conflict.intent = Some(journal::Intent {
            version: u64::MAX,
            len: u64::MAX,
            sha256: "f".repeat(64),
        });
        // Each text escapes to `escaped` bytes: control characters six
        // each, the rest one.
        let escaped = (limit - size(&no_conflict)) / 2;
        let text = format!(
            "{}{}",
            "\u{1}".repeat((escaped / 6) as usize),
            "a".repeat((escaped % 6) as usize)
        );
        {
            let mut st = session.lock_state();
            st.text = text.clone();
            st.baseline.content = text.clone();
            st.write_budget = write_budget;
        }
        let plain = {
            let st = session.lock_state();
            RecoveryRecord::new(
                RecoveryKind::Document,
                "a.md".into(),
                RecoveryAuthority {
                    content: st.text.clone(),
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
                RecoveryState::Dirty,
            )
        };
        assert!(size(&plain) <= limit, "the record fits plain");
        let mut longest = no_conflict;
        longest.authority.content = text.clone();
        longest.baseline.content = text;
        assert!(
            size(&longest) <= limit,
            "and with a journal id and an intent"
        );
        assert!(
            !session.record_fits(),
            "and not with a conflict beside them"
        );
    }

    /// Leave `text` as the dirty record of `path` the way a process that
    /// ended before its flush leaves it: confirmed, recorded, not written.
    async fn leave_dirty_record(fx: &Fixture, path: &str, changes: Value) {
        let (handle, mut frames) = attach(fx, path, "w-before", None).await;
        drain(&mut frames);
        handle
            .push(Ok(&fx.workspace), 0, None, vec![update("c1", changes)])
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(fx, path).as_deref(), Some("dirty"));
        // The process ends: no flusher of this registry runs again.
        drop(handle);
    }

    #[tokio::test]
    async fn a_flush_that_cleans_the_session_removes_its_record() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "Y"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(&fx, "a.md").as_deref(), Some("dirty"));
        assert!(flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "helloY");
        assert!(
            !sidecar_record(&fx, "a.md").exists(),
            "a clean session keeps no record"
        );
    }

    /// The record lock covers the capture that decides a removal through
    /// its IO. A flush decides "clean, remove" and is held there; a push
    /// makes the session dirty and the flusher tick writes its record. The
    /// removal must not delete that newer record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_record_removal_never_deletes_the_record_of_a_newer_state() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "X"]]))],
            )
            .await
            .unwrap();
        let session = Arc::clone(handle.session());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        session.test_hold_next_record(RecordGate {
            entered: entered_tx,
            release: release_rx,
        });
        let flush = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(
                async move { flush_session(&session, &workspace, &SelfWrites::new()).await },
            )
        };
        // The flush wrote X and decided to remove the record of its clean
        // state; it waits at the gate.
        entered_rx.await.unwrap();
        // The next push waits for the slot the held removal holds.
        let typing = {
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move {
                handle
                    .push(
                        Ok(&workspace),
                        1,
                        None,
                        vec![update("c1", json!([6, [0, "Y"]]))],
                    )
                    .await
                    .map(|_| ())
            })
        };
        let tick = {
            let session = Arc::clone(&session);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { session.persist_pending_recovery(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        release_tx.send(()).unwrap();
        assert!(flush.await.unwrap());
        typing.await.unwrap().unwrap();
        tick.await.unwrap();
        let record: Value =
            serde_json::from_slice(&std::fs::read(sidecar_record(&fx, "a.md")).unwrap()).unwrap();
        assert_eq!(record["authority"], "helloXY");
        assert_eq!(record["lifecycle"]["state"], "dirty");
    }

    #[tokio::test]
    async fn the_open_loads_a_dirty_record_as_a_detached_session() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").expect("a loaded session");
        assert_eq!(session.http_read_view().content, "helloY");
        assert!(session.holds_unwritten_text());
        assert!(session.detached_at.load(Ordering::Relaxed) > 0);
        assert!(restarted.recovery_notices().is_empty());
        // The flusher treats it as any detached session: it writes the text
        // and the record goes.
        backdate_dirty(&session);
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "helloY");
        assert!(!sidecar_record(&fx, "a.md").exists());
    }

    #[tokio::test]
    async fn the_open_sweeps_clean_removed_and_skipped_records() {
        let fx = fixture(&[("clean.md", "c"), ("removed.md", "r")]);
        let store = fx.workspace.editor_sessions().unwrap();
        let write = |path: &str, json: Value| {
            store
                .write_atomic_stream(
                    &format!("v1/documents/{path}.json"),
                    chan_workspace::AtomicWriteKind::Bytes,
                    |sink| sink.write_chunk(json.to_string().as_bytes()),
                )
                .unwrap();
        };
        let record = |path: &str, state: Value| {
            json!({
                "format": 1, "kind": "document", "path": path,
                "authority": "c", "authority_version": 0, "write_budget": 1024,
                "flushed_mtime_ns": null,
                "baseline": {"content": "c", "content_hash": content_hash("c"),
                              "mtime_ns": null, "authority_version": 0},
                "lifecycle": state,
            })
        };
        write("clean.md", record("clean.md", json!({"state": "clean"})));
        write(
            "removed.md",
            record("removed.md", json!({"state": "removed"})),
        );
        write(
            "skipped.md",
            json!({"format": 1, "kind": "document", "path": "skipped.md", "skipped": true}),
        );
        write("corrupt.md", json!({"not": "a record"}));

        let registry = Arc::new(DocRegistry::new());
        load_on_blocking(&registry, &fx.workspace).await;
        assert!(registry.sessions_snapshot().is_empty());
        assert_eq!(
            recovery::list(&fx.workspace, RecoveryKind::Document).unwrap(),
            Vec::<String>::new(),
            "settled records are swept; one the reader cannot use is set aside"
        );
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/corrupt.md.json");
        assert_eq!(
            std::fs::read(&aside).unwrap(),
            json!({"not": "a record"}).to_string().as_bytes()
        );
        let notices = registry.recovery_notices();
        let [RecoveryNotice::Unusable { path, record, .. }] = notices.as_slice() else {
            panic!("one notice of the record set aside: {notices:?}");
        };
        assert_eq!(
            (path.as_str(), std::path::Path::new(record)),
            ("corrupt.md", aside.as_path())
        );
        // A later open tells of it again, and a look at the disk no more once
        // it is removed.
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices_on_disk(&fx.workspace), notices);
        std::fs::remove_file(&aside).unwrap();
        assert_eq!(
            restarted.recovery_notices_on_disk(&fx.workspace),
            Vec::new()
        );
        assert_eq!(restarted.recovery_notices(), Vec::new());
    }

    /// A session an attach builds from the file beside a record the reader
    /// cannot use never removes or writes over that record: the attach sets
    /// it aside first and tells of it.
    #[tokio::test]
    async fn an_attach_sets_aside_a_record_it_cannot_use() {
        let fx = fixture(&[("a.md", "hello")]);
        fx.workspace
            .editor_sessions()
            .unwrap()
            .write_atomic_stream(
                "v1/documents/a.md.json",
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| sink.write_chunk(b"{not json"),
            )
            .unwrap();
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "Y"]]))],
            )
            .await
            .unwrap();
        backdate_dirty(handle.session());
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "helloY");
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/a.md.json");
        assert_eq!(std::fs::read(&aside).unwrap(), b"{not json");
        assert!(matches!(
            fx.registry.recovery_notices().as_slice(),
            [RecoveryNotice::Unusable { path, .. }] if path == "a.md"
        ));
    }

    #[tokio::test]
    async fn the_open_keeps_a_record_whose_file_is_gone_as_a_draft_and_frees_the_path() {
        let fx = fixture(&[("notes/a.md", "hello"), ("notes-a.md", "taken")]);
        leave_dirty_record(&fx, "notes/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("notes/a.md")).unwrap();
        // A draft already holds the name the path gives.
        fx.workspace
            .create_draft("recovered-notes-a.md", "a.md", "other")
            .unwrap();

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { path, draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(path, "notes/a.md");
        assert_eq!(draft, "recovered-notes-a.md-2");
        let primary = fx.workspace.drafts_dir().join(draft).join("draft.md");
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY");
        assert!(restarted.get("notes/a.md").is_none());
        assert!(!sidecar_record(&fx, "notes/a.md").exists());

        // A new file at the path starts clean.
        fx.workspace.write_text("notes/a.md", "fresh").unwrap();
        let mut handle = restarted
            .attach(&fx.workspace, "notes/a.md", "w1", None)
            .await
            .unwrap();
        let snapshot = drain(&mut handle.take_frames()).remove(0);
        assert_eq!(
            (snapshot["doc"].as_str(), snapshot["conflicted"].as_bool()),
            (Some("fresh"), Some(false))
        );
    }

    #[tokio::test]
    async fn the_open_tells_of_a_recovery_that_became_a_conflict() {
        let fx = fixture(&[("a.md", "one\n")]);
        leave_dirty_record(&fx, "a.md", json!([3, [0, " local"], 1])).await;
        fx.external_write("a.md", "one disk\n");

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(
            restarted.recovery_notices(),
            vec![RecoveryNotice::Conflict {
                path: "a.md".into()
            }]
        );
        let session = restarted.get("a.md").unwrap();
        assert!(session.http_write_view().conflict_mtime_ns.is_some());
        // Loading again adds nothing new.
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices().len(), 1);
    }

    #[tokio::test]
    async fn the_open_skips_a_path_that_already_has_a_session() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "Y"]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        let live = Arc::clone(handle.session());

        load_on_blocking(&fx.registry, &fx.workspace).await;
        assert!(Arc::ptr_eq(&live, &fx.registry.get("a.md").unwrap()));
    }

    /// The open-time load holds each path's lock, as an attach does, so a
    /// path is never built twice or loaded under a write's last check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_open_loads_a_record_under_its_paths_lock() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        let restarted = Arc::new(DocRegistry::new());
        let held = restarted.path_locks().lock("a.md").await;
        let loader = {
            let restarted = Arc::clone(&restarted);
            let workspace = Arc::clone(&fx.workspace);
            tokio::spawn(async move { restarted.load_recoveries(&workspace).await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            restarted.get("a.md").is_none(),
            "nothing is loaded while the path's lock is held"
        );
        drop(held);
        loader.await.unwrap();
        assert!(restarted.get("a.md").is_some());
    }

    #[tokio::test]
    async fn a_recovered_record_whose_file_was_emptied_conflicts() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        fx.external_write("a.md", "");
        let (_after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("helloY"), Some(true)),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn a_recovered_record_whose_empty_file_is_its_baseline_stays_dirty() {
        let fx = fixture(&[("a.md", "")]);
        leave_dirty_record(&fx, "a.md", json!([[0, "Y"]])).await;
        let (after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("Y"), Some(false)),
            "{answer}"
        );
        assert!(after.session().holds_unwritten_text());
    }

    /// The merge at load takes the disk it read as its baseline, so the
    /// flush that follows is checked against those bytes and writes the
    /// merged text, never the record's text over the outside edit.
    #[tokio::test]
    async fn a_recovered_merge_is_flushed_over_the_disk_it_merged() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, " local"], 12])).await;
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").unwrap();
        assert!(flush_session(&session, &fx.workspace, &fx.self_writes).await);
        assert_eq!(
            fx.workspace.read_text("a.md").unwrap(),
            "alpha local\nbeta\ngamma disk\n"
        );
    }

    /// After a merge at load, an outside edit that keeps the file's time is
    /// caught by the flush's check of the bytes the merge read, which is the
    /// session's baseline: the flush does not write over it.
    #[tokio::test]
    async fn a_recovered_merge_does_not_overwrite_an_edit_that_kept_the_file_time() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, " local"], 12])).await;
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").unwrap();
        let kept = fx.workspace.stat("a.md").unwrap().mtime_ns.unwrap();
        fx.external_write_keeping_mtime("a.md", "alpha\nbeta\ngamma DISK\n", kept);
        let flushed = flush_session(&session, &fx.workspace, &fx.self_writes).await;
        assert_eq!(
            (flushed, fx.workspace.read_text("a.md").unwrap().as_str()),
            (false, "alpha\nbeta\ngamma DISK\n")
        );
    }

    /// A dirty record whose text went back to its baseline (an edit typed
    /// and taken back) over a file emptied while the server was down: the
    /// merge would adopt the empty file, and an empty read that is not the
    /// baseline is never merged, so the text is kept in conflict.
    #[tokio::test]
    async fn a_recovered_record_back_at_its_baseline_keeps_its_text_over_an_emptied_file() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w-before", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "Y"]]))],
            )
            .await
            .unwrap();
        handle
            .push(
                Ok(&fx.workspace),
                1,
                None,
                vec![update("c1", json!([5, [1]]))],
            )
            .await
            .unwrap();
        fx.registry.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(&fx, "a.md").as_deref(), Some("dirty"));
        drop(handle);
        fx.external_write("a.md", "");
        let (_after, answer) = attach_after_restart(&fx, "a.md", None).await;
        assert_eq!(
            (answer["doc"].as_str(), answer["conflicted"].as_bool()),
            (Some("hello"), Some(true)),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn an_attach_hears_the_last_flush_error_while_failures_persist() {
        let fx = fixture(&[("a.md", "x")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([1, [0, "y"]]))],
            )
            .await
            .unwrap();
        drain(&mut frames);
        handle.session().test_fail_after_preflight();
        assert!(!flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);

        let (_second, mut second_frames) = attach(&fx, "a.md", "w2", None).await;
        let fresh = drain(&mut second_frames);
        assert_eq!(types(&fresh), vec!["snapshot", "flush"], "{fresh:?}");
        assert!(fresh[1]["error"].is_string());
        let (_third, mut third_frames) = attach(&fx, "a.md", "w3", Some(1)).await;
        let resumed = drain(&mut third_frames);
        assert!(
            resumed
                .last()
                .is_some_and(|frame| frame["type"] == "flush" && frame["error"].is_string()),
            "{resumed:?}"
        );
    }

    #[tokio::test]
    async fn a_conflicted_sessions_flush_reports_that_it_wrote_nothing() {
        let fx = fixture(&[("a.md", "base")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        fx.external_write("a.md", "disk");
        let stat = fx.workspace.stat("a.md").unwrap();
        handle.session().test_force_conflict("disk".into(), &stat);
        drain(&mut frames);
        handle.session().lock_state().flush_now = true;
        assert!(!flush_session(handle.session(), &fx.workspace, &fx.self_writes).await);
        let seen = drain(&mut frames);
        assert!(
            seen.iter()
                .any(|frame| frame["type"] == "flush" && frame["error"].is_string()),
            "{seen:?}"
        );
    }

    /// A shutdown that finds the workspace cell gone flushes nothing and
    /// writes no record: a session whose last edit reached neither its file
    /// nor its record says so and is kept, not closed, so its text is not
    /// let go; a clean session closes.
    #[tokio::test]
    async fn a_close_with_no_workspace_keeps_text_that_reached_no_record() {
        let fx = fixture(&[("a.md", "x"), ("b.md", "clean")]);
        let (dirty, mut dirty_frames) = attach(&fx, "a.md", "w1", None).await;
        let (_clean, mut clean_frames) = attach(&fx, "b.md", "w1", None).await;
        drain(&mut dirty_frames);
        drain(&mut clean_frames);
        dirty.session().apply_replace("c1", "xy").unwrap();
        drain(&mut dirty_frames);
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        let seen = drain(&mut dirty_frames);
        assert_eq!(types(&seen), vec!["flush"], "{seen:?}");
        assert!(seen[0]["error"].is_string());
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some("xy".to_string()),
            "the close let go of text no record holds"
        );
        assert_eq!(types(&drain(&mut clean_frames)), vec!["closed"]);
    }

    #[tokio::test]
    async fn flush_all_names_the_paths_whose_text_is_not_written() {
        let fx = fixture(&[("a.md", "x"), ("b.md", "base")]);
        let (dirty, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        dirty
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([1, [0, "y"]]))],
            )
            .await
            .unwrap();
        let (conflicted, _conflict_frames) = attach(&fx, "b.md", "w1", None).await;
        fx.external_write("b.md", "disk");
        let stat = fx.workspace.stat("b.md").unwrap();
        conflicted
            .session()
            .test_force_conflict("disk".into(), &stat);
        assert_eq!(
            fx.registry.flush_all(&fx.workspace, &fx.self_writes).await,
            vec!["b.md".to_string()],
            "the dirty one is written; the conflict is not"
        );
        assert_eq!(fx.workspace.read_text("a.md").unwrap(), "xy");
        assert_eq!(fx.registry.sessions_snapshot().len(), 2, "nothing closed");
    }

    #[tokio::test]
    async fn an_attach_to_a_removed_session_hears_removed_after_its_catch_up() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        let epoch = handle.session().epoch().to_string();
        drain(&mut frames);
        // A session turns removed once its file is gone.
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        handle.session().mark_removed();
        drain(&mut frames);

        let (_fresh, mut fresh_frames) = attach(&fx, "a.md", "w2", None).await;
        assert_eq!(
            types(&drain(&mut fresh_frames)),
            vec!["snapshot", "removed"]
        );
        let (_resumed, mut resumed_frames) =
            attach_naming(&fx, "a.md", "w3", Some(0), Some(&epoch)).await;
        let resumed = drain(&mut resumed_frames);
        assert_eq!(
            resumed.last().map(|frame| frame["type"].clone()),
            Some(json!("removed")),
            "{resumed:?}"
        );
    }

    /// A session that turns removed holds no text the file lacks, so no
    /// write of it can be failing: an attach hears `removed`, never a flush
    /// error left from before. The clean state beside a kept error is set
    /// here directly.
    #[tokio::test]
    async fn a_removed_session_keeps_no_flush_error() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        {
            let mut st = handle.session().lock_state();
            st.flush_failures = 1;
            st.last_flush_error = Some("disk full".into());
        }
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        handle.session().mark_removed();
        let (_late, mut late_frames) = attach(&fx, "a.md", "w2", None).await;
        assert_eq!(types(&drain(&mut late_frames)), vec!["snapshot", "removed"]);
    }

    /// A first attach refuses a document whose recovery record could not be
    /// written: two copies of five MiB of control characters, which JSON
    /// writes six bytes each, pass the reader's 50 MiB limit.
    #[tokio::test]
    async fn an_attach_refuses_a_document_whose_record_cannot_fit() {
        let text = "\u{1}".repeat(5 * 1024 * 1024);
        let fx = fixture(&[]);
        // A legacy file past the editor's write limit, written around it.
        std::fs::write(fx.root.path().join("big.md"), &text).unwrap();
        let refused = fx
            .registry
            .attach(&fx.workspace, "big.md", "w1", None)
            .await;
        assert!(matches!(refused, Err(AttachError::RecordTooLarge)));
        assert!(fx.registry.get("big.md").is_none());
    }

    // ---- what the open-time load keeps ------------------------------------

    /// Run the open-time load as the open runs it.
    async fn load_on_blocking(registry: &Arc<DocRegistry>, workspace: &Arc<Workspace>) {
        registry.load_recoveries(workspace).await;
    }

    fn draft_names(fx: &Fixture) -> Vec<String> {
        fx.workspace
            .list_drafts()
            .unwrap()
            .into_iter()
            .map(|draft| draft.name)
            .collect()
    }

    /// Text a forget's own close cannot write is kept: the close records it,
    /// and the removal, which looks at the record store after the close,
    /// refuses over that record and wipes nothing.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forget_whose_close_cannot_write_the_text_keeps_it() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        let lib = chan_workspace::Library::open_at(fx._cfg.path().join("config.toml")).unwrap();
        let root = fx.root.path().to_path_buf();
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle.session().apply_replace("c1", "helloY").unwrap();
        let record = sidecar_record(&fx, "a.md");
        assert!(!record.exists(), "fixture: no flusher pass wrote a record");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = std::fs::write(root.join("probe"), b"").is_ok();
        let unwritten = fx
            .registry
            .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
            .await;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert_eq!(unwritten.unwritten, vec!["a.md".to_string()]);
        assert!(unwritten.kept.is_empty());
        assert!(
            record.is_file(),
            "the close recorded the text it could not write"
        );
        drop(handle);
        let Fixture {
            workspace,
            registry,
            ..
        } = fx;
        drop(registry);
        drop(workspace);
        let refused = lib.unregister_workspace(
            &root,
            chan_workspace::UnsavedText::Refuse,
            &crate::settle_recovery_records,
        );
        assert!(
            matches!(
                &refused,
                Err(ChanError::UnsavedRecoveryText { records, .. })
                    if records == &["v1/documents/a.md.json".to_string()]
            ),
            "the forget after the close answered {refused:?}"
        );
        assert!(record.is_file(), "the refused forget wiped the record");
        assert_eq!(lib.list_workspaces().len(), 1);
    }

    /// A close writes every session's record before it writes any file, so a
    /// write to the workspace that stalls cannot keep the text from its
    /// record: the record write, held here at its gate, comes while the
    /// file still holds what it held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_records_the_text_before_it_writes_the_file() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "Y"]]))],
            )
            .await
            .unwrap();
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_record(RecordGate {
            entered,
            release: released,
        });
        let closing = {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move {
                let _closed = fx
                    .registry
                    .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
                    .await;
            })
        };
        at_record.await.unwrap();
        let on_disk = std::fs::read_to_string(fx.root.path().join("a.md")).unwrap();
        release.send(()).unwrap();
        closing.await.unwrap();
        assert_eq!(
            on_disk, "hello",
            "the close wrote the file before it recorded the text"
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("a.md")).unwrap(),
            "helloY"
        );
    }

    /// An edit pushed while a close writes or removes the session's record
    /// (held here at its gate) is not let go by the close: the close writes
    /// it to the file, records it, or keeps the session open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_pushed_during_a_close_is_written_recorded_or_kept() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "X"]]))],
            )
            .await
            .unwrap();
        handle.session().persist_recovery(&fx.workspace).await;
        let (entered, at_record) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        handle.session().test_hold_next_record(RecordGate {
            entered,
            release: released,
        });
        let closing = {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move {
                let _closed = fx
                    .registry
                    .close_all("shutdown", Some(&fx.workspace), &fx.self_writes)
                    .await;
            })
        };
        at_record.await.unwrap();
        let pushed = handle
            .push(
                Ok(&fx.workspace),
                1,
                None,
                vec![update("c1", json!([6, [0, "Y"]]))],
            )
            .await;
        release.send(()).unwrap();
        closing.await.unwrap();
        let on_disk = std::fs::read_to_string(fx.root.path().join("a.md")).unwrap();
        let recorded = std::fs::read(sidecar_record(&fx, "a.md"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|record| record["authority"].as_str().map(str::to_string));
        let kept = fx
            .registry
            .get("a.md")
            .map(|session| session.http_read_view().content);
        assert!(
            pushed.is_err()
                || on_disk == "helloXY"
                || recorded.as_deref() == Some("helloXY")
                || kept.as_deref() == Some("helloXY"),
            "the edit was taken ({pushed:?}) and let go: the file holds {on_disk:?}, \
             the record {recorded:?}, the registry {kept:?}"
        );
    }

    /// A close keeps open a session whose text reached neither its file nor
    /// its record (a read-only folder and a read-only record directory): the
    /// session stays in its registry with its text and its attachment, hears
    /// that the text is not written and no `closed`, and stays open to the
    /// next edit, which the read-only record directory refuses as not
    /// recorded, the text unchanged.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_keeps_a_session_whose_text_reached_neither_its_file_nor_its_record() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle.session().apply_replace("c1", "helloY").unwrap();
        let records = sidecar_record(&fx, "a.md").parent().unwrap().to_path_buf();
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
        let kept = fx
            .registry
            .get("a.md")
            .map(|session| session.http_read_view().content);
        let seen: Vec<String> = drain(&mut frames)
            .iter()
            .map(|frame| frame["type"].as_str().unwrap_or("?").to_string())
            .collect();
        let pushed = handle
            .push(
                Ok(&fx.workspace),
                1,
                None,
                vec![update("c1", json!([6, [0, "Z"]]))],
            )
            .await;
        let after = handle.session().http_read_view().content;
        mode(&root, 0o755);
        mode(&records, 0o755);
        if privileged {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            return;
        }
        assert_eq!(
            kept.as_deref(),
            Some("helloY"),
            "the close let go of text it could neither write nor record"
        );
        assert!(!seen.iter().any(|kind| kind == "closed"), "{seen:?}");
        assert_eq!(
            (format!("{pushed:?}"), after.as_str()),
            ("Err(NotRecorded)".to_string(), "helloY"),
            "(the next edit under the read-only record directory, the text after it)"
        );
    }

    /// A record write that fails leaves the record pending: the flusher's
    /// next tick tries it again, and a close with no workspace to write a
    /// record to keeps the session, whose text no record holds.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_write_that_fails_leaves_the_record_pending() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle.session().apply_replace("c1", "helloY").unwrap();
        let records = sidecar_record(&fx, "a.md").parent().unwrap().to_path_buf();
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
            fx.registry.get("a.md").is_some(),
            "the close let go of text no record holds"
        );
    }

    /// A classic write's text is held by no record until the write that
    /// follows records it: a close with no workspace to write a record to
    /// keeps the session.
    #[tokio::test]
    async fn a_replaced_text_is_kept_by_a_close_until_a_record_holds_it() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle.session().apply_replace("$http", "replaced").unwrap();
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some("replaced".to_string()),
            "the close let go of text no record holds"
        );
    }

    /// The text a classic write gave the session through the files route is
    /// recorded at its commit, before any reader is served it: a close with
    /// no workspace to write a record to has nothing to keep and lets the
    /// session go, and a load over a copy of the store serves the text.
    #[tokio::test]
    async fn a_classic_writes_text_is_recorded_at_its_commit_so_a_close_lets_its_session_go() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        let session = handle.session();
        let outcome = session
            .apply_http_replace(
                &fx.workspace,
                "$http",
                "replaced",
                current_preconditions(session),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, HttpReplaceOutcome::Applied { .. }),
            "fixture: the write was taken"
        );
        let _closed = fx
            .registry
            .close_all("shutdown", None, &fx.self_writes)
            .await;
        let copy = crashed_copy(&fx);
        assert_eq!(
            (
                fx.registry
                    .get("a.md")
                    .map(|session| session.http_read_view().content),
                served(&copy, "a.md").await.1
            ),
            (None, json!("replaced")),
            "(the session after the close, what a copy of the store serves)"
        );
    }

    /// The close a test drives: one that keeps a session whose text it
    /// could not keep otherwise.
    async fn close_keeping(fx: &Fixture) -> ClosedSessions {
        fx.registry
            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
            .await
    }

    /// A close takes no edit while it runs: every push from its first record
    /// write to its last is refused as during a reset, so nothing enters a
    /// session between the close's look at its text and the session's end,
    /// and the close lets the session go over the text it wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_takes_no_edit_while_it_runs() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "X"]]))],
            )
            .await
            .unwrap();
        handle.session().persist_recovery(&fx.workspace).await;
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move { close_keeping(&fx).await })
        };
        let mut pushes = Vec::new();
        let closed = at_each_record_write(&session, closing, |_| {
            let view = session.http_read_view();
            let end = view.content.encode_utf16().count();
            pushes.push(
                futures::FutureExt::now_or_never(handle.push(
                    Ok(&fx.workspace),
                    view.authority_version,
                    None,
                    vec![update("c1", json!([end, [0, "Y"]]))],
                ))
                .expect("a push answers in one poll"),
            );
        })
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
            "the close of written text kept {:?} and left unwritten {:?}",
            closed.kept,
            closed.unwritten
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("a.md")).unwrap(),
            "helloX"
        );
    }

    /// A close keeps a session whose text changes after each of its writes,
    /// here at every record write by a replace no freeze stops: it writes
    /// again a bounded number of times, and a session that still holds text
    /// in neither its file nor its record stays open with that text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_keeps_a_session_whose_text_changes_after_each_write() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move { close_keeping(&fx).await })
        };
        let mut last = String::new();
        let closed = at_each_record_write(&session, closing, |write| {
            last = format!("hello {write}");
            session.apply_replace("$test", &last).unwrap();
        })
        .await;
        assert_eq!(closed.kept, vec!["a.md".to_string()]);
        assert_eq!(
            fx.registry
                .get("a.md")
                .map(|session| session.http_read_view().content),
            Some(last),
            "the close let go of text that changed after its last write"
        );
    }

    /// A close whose flush and record write both held while its session took
    /// newer text in between, here once by a replace no freeze stops, writes
    /// that text too before it calls the session kept: kept means a write
    /// failed, and this close lets the session go over the newer text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_close_writes_again_text_that_changed_after_its_record() {
        let fx = Arc::new(fixture(&[("a.md", "hello")]));
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        handle
            .push(
                Ok(&fx.workspace),
                0,
                None,
                vec![update("c1", json!([5, [0, "X"]]))],
            )
            .await
            .unwrap();
        let session = Arc::clone(handle.session());
        let closing = || {
            let fx = Arc::clone(&fx);
            tokio::spawn(async move { close_keeping(&fx).await })
        };
        // Writes 1 to 4: the close's record, the flush's intent, its
        // settlement, the record of the state the flush leaves.
        let closed = at_each_record_write(&session, closing, |write| {
            if write == 4 {
                session.apply_replace("$test", "hello changed").unwrap();
            }
        })
        .await;
        assert_eq!(
            (closed.kept.len(), closed.unwritten.len()),
            (0, 0),
            "the close kept {:?} and left unwritten {:?} with every write holding",
            closed.kept,
            closed.unwritten
        );
        assert_eq!(
            std::fs::read_to_string(fx.root.path().join("a.md")).unwrap(),
            "hello changed"
        );
        assert!(fx.registry.get("a.md").is_none());
    }

    /// A forget refuses over the draft an open made of a gone file's record:
    /// the draft holds text that is in no file, and a forget wipes the
    /// drafts. With the text discarded the forget goes ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forget_refuses_over_the_draft_an_open_made_of_a_gone_files_record() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(draft_names(&fx), vec!["recovered-a.md".to_string()]);
        assert!(
            !sidecar_record(&fx, "a.md").exists(),
            "the open kept the record"
        );
        let lib = chan_workspace::Library::open_at(fx._cfg.path().join("config.toml")).unwrap();
        let root = fx.root.path().to_path_buf();
        let draft = fx.workspace.drafts_dir().join("recovered-a.md");
        drop(restarted);
        let Fixture {
            workspace,
            registry,
            ..
        } = fx;
        drop(registry);
        drop(workspace);
        let refused = lib.unregister_workspace(
            &root,
            chan_workspace::UnsavedText::Refuse,
            &crate::settle_recovery_records,
        );
        assert!(
            refused.is_err() && draft.is_dir(),
            "the forget over the draft answered {refused:?}"
        );
        assert!(
            refused.unwrap_err().to_string().contains("recovered-a.md"),
            "the refusal does not name the draft"
        );
        assert_eq!(lib.list_workspaces().len(), 1);
        lib.unregister_workspace(
            &root,
            chan_workspace::UnsavedText::Discard,
            &crate::settle_recovery_records,
        )
        .unwrap();
        assert!(lib.list_workspaces().is_empty());
    }

    /// A record that fails one read for an I/O error (here, a mode that
    /// refuses the read) is not a record this reader cannot use: the open
    /// leaves it where it is, sets nothing aside and tells of nothing, and a
    /// later open that can read it loads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_that_fails_one_read_is_loaded_once_readable() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        let record = sidecar_record(&fx, "a.md");
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/a.md.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let left = (
            record.is_file(),
            aside.exists(),
            restarted.get("a.md").is_some(),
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
            "the open over a record it could not read"
        );
        let again = Arc::new(DocRegistry::new());
        load_on_blocking(&again, &fx.workspace).await;
        assert_eq!(
            again.get("a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string())
        );
    }

    /// An attach that cannot read a path's record for an I/O error builds no
    /// session, which could remove or write over that record: it refuses,
    /// and the record stays where it is, set aside nowhere.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_attach_refuses_over_a_record_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        let record = sidecar_record(&fx, "a.md");
        let aside = fx
            .workspace
            .paths()
            .editor_sessions
            .join("unusable/documents/a.md.json");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read(&record).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        let attached = restarted.attach(&fx.workspace, "a.md", "w2", None).await;
        let left = (attached.is_err(), record.is_file(), aside.exists());
        if record.is_file() {
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 file");
            return;
        }
        assert_eq!(
            left,
            (true, true, false),
            "the attach over a record it could not read"
        );
    }

    /// An attach while the record store cannot be opened builds no session:
    /// one built then could write or remove, once the store opens, a record
    /// the attach never read. The record stays where it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_attach_refuses_while_the_record_store_cannot_be_opened() {
        use std::os::unix::fs::PermissionsExt;
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("a.md"), "hello").unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let store = lib
            .workspace_paths_for(root.path())
            .unwrap()
            .editor_sessions;
        let record = store.join("v1/documents/a.md.json");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, b"recovery record").unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        // The workspace's sidecar directory, which the store is opened under,
        // cannot be searched: the store's first open fails.
        let sidecar = store.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sidecar).is_ok();
        let registry = Arc::new(DocRegistry::new());
        let attached = registry.attach(&workspace, "a.md", "w1", None).await;
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert!(
            attached.is_err(),
            "the attach beside a store it could not open built a session"
        );
        assert_eq!(std::fs::read(&record).unwrap(), b"recovery record");
    }

    /// A file the load cannot look at, behind a directory it may not search,
    /// is not a file that is gone: the record stays, no draft is made, and a
    /// later open that can see the file loads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_open_keeps_a_record_whose_file_it_cannot_look_at() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("sub/a.md", "hello")]);
        leave_dirty_record(&fx, "sub/a.md", json!([5, [0, "Y"]])).await;
        let sub = fx.root.path().join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&sub).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            (
                record_state(&fx, "sub/a.md").as_deref(),
                draft_names(&fx),
                restarted.recovery_notices(),
            ),
            (Some("dirty"), Vec::<String>::new(), Vec::new()),
            "the record of a file the open could not look at"
        );
        let again = Arc::new(DocRegistry::new());
        load_on_blocking(&again, &fx.workspace).await;
        assert_eq!(
            again.get("sub/a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string())
        );
    }

    /// A directory at a record's path is not a file that is gone either: the
    /// record's text is not moved to a draft, and the path keeps it.
    #[tokio::test]
    async fn the_open_keeps_a_record_whose_path_is_a_directory_now() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        std::fs::create_dir(fx.root.path().join("a.md")).unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(draft_names(&fx), Vec::<String>::new());
        assert!(
            sidecar_record(&fx, "a.md").exists(),
            "the record of a path that is a directory now"
        );
        assert_eq!(
            restarted.get("a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string())
        );
    }

    /// A directory of the record store that cannot be read costs its own
    /// records alone: the open loads every other one.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_open_loads_the_records_beside_a_directory_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[("a.md", "hello"), ("sub/b.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        // The same unwritten text for sub/b.md, its record in a directory of
        // its own.
        let Ok(recovery::Stored::Record(a)) =
            recovery::read(&fx.workspace, RecoveryKind::Document, "a.md")
        else {
            panic!("the dirty record of a.md");
        };
        let b = RecoveryRecord::new(
            RecoveryKind::Document,
            "sub/b.md".into(),
            a.authority.clone(),
            a.baseline.clone(),
            RecoveryState::Dirty,
        );
        recovery::store(&fx.workspace, &b).unwrap();
        let locked = sidecar_record(&fx, "sub/b.md")
            .parent()
            .unwrap()
            .to_path_buf();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let privileged = std::fs::read_dir(&locked).is_ok();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if privileged {
            eprintln!("SKIPPED: this process reads a 0o000 directory");
            return;
        }
        assert_eq!(
            restarted.get("a.md").map(|s| s.http_read_view().content),
            Some("helloY".to_string()),
            "the record the open could list is loaded"
        );
    }

    /// A session built from a record at an attach writes or removes that
    /// record as any loaded session does: one that settles clean, because
    /// the file holds the recovered text, leaves no record behind.
    #[tokio::test]
    async fn a_session_an_attach_builds_from_a_record_updates_the_record() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
        // The file got the text before the process ended; the record did not
        // hear of it.
        fx.external_write("a.md", "helloY");
        let restarted = Arc::new(DocRegistry::new());
        let mut handle = restarted
            .attach(&fx.workspace, "a.md", "w1", None)
            .await
            .unwrap();
        drain(&mut handle.take_frames());
        assert!(!handle.session().holds_unwritten_text());
        restarted.flush_pass(&fx.workspace, &fx.self_writes).await;
        assert_eq!(record_state(&fx, "a.md"), None, "a clean session's record");
    }

    /// A recovered draft is a draft as the drafts module knows one: adding an
    /// image beside its text keeps it listed, with its text as the primary.
    #[tokio::test]
    async fn a_recovered_draft_keeps_its_text_as_primary_beside_an_attachment() {
        let fx = fixture(&[("notes/a.md", "hello")]);
        leave_dirty_record(&fx, "notes/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("notes/a.md")).unwrap();
        let restarted = Arc::new(DocRegistry::new());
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
            .expect("a recovered draft with an attachment");
        let primary = fx
            .workspace
            .drafts_dir()
            .join(draft)
            .join(&inspected.primary_path);
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY");
        assert!(draft_names(&fx).contains(draft));
    }

    /// An open that made the draft and did not remove the record leaves
    /// both; the next open in the same process finds the draft it published
    /// still holding the text and does not make a second one.
    #[tokio::test]
    async fn an_open_that_ended_after_its_draft_finds_that_draft_again() {
        let fx = fixture(&[("notes/a.md", "hello")]);
        leave_dirty_record(&fx, "notes/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_file(fx.root.path().join("notes/a.md")).unwrap();
        let record = match recovery::read(&fx.workspace, RecoveryKind::Document, "notes/a.md") {
            Ok(recovery::Stored::Record(record)) => record,
            _ => panic!("the dirty record"),
        };
        // The first open's draft, as `keep_as_draft` made it, with the record
        // still in place.
        let first =
            recovery::keep_as_draft(&fx.workspace, &record, &record.authority.content).unwrap();
        recovery::store(&fx.workspace, &record).unwrap();
        let RecoveryNotice::Draft { draft: made, .. } = first else {
            panic!("a draft notice");
        };

        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(
            (draft, draft_names(&fx)),
            (&made, vec![made.clone()]),
            "one draft for one recovered text"
        );
        assert_eq!(record_state(&fx, "notes/a.md"), None);
    }

    /// Leave a dirty record of `a.md` holding `helloY` and, beside it, its
    /// journal of one batch for each of `texts`, the text it makes, and
    /// remove the file. Answers the journal's bytes.
    async fn leave_a_gone_files_pair(fx: &Fixture, texts: &[&str]) -> Vec<u8> {
        leave_dirty_record(fx, "a.md", json!([5, [0, "Y"]])).await;
        let Ok(recovery::Stored::Record(record)) =
            recovery::read(&fx.workspace, RecoveryKind::Document, "a.md")
        else {
            panic!("the dirty record");
        };
        let id = record.journal.clone().expect("a journal id");
        let version = record.authority.version;
        let mut bytes = journal::start(&id, version).unwrap();
        let mut previous = record.authority.content.clone();
        for (n, next) in texts.iter().enumerate() {
            let update = UpdateJson {
                client_id: "c1".into(),
                changes: changes::replace_diff(&previous, next),
            };
            bytes.extend(journal::batch_frame(version + n as u64, &[update], next).unwrap());
            previous = next.to_string();
        }
        let made = fx
            .workspace
            .editor_sessions()
            .unwrap()
            .create_exclusive("v1/documents/a.md.journal", &bytes);
        assert!(matches!(
            made,
            chan_workspace::sidecar_store::Outcome::Done(_)
        ));
        std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
        bytes
    }

    /// Record, in order, the first publication of a draft in `fx`'s drafts
    /// and its last sync, and every removal in its record store.
    fn watch_draft_and_removals(
        fx: &Fixture,
    ) -> (
        chan_workspace::sidecar_store::stages::Observing,
        Arc<Mutex<Vec<String>>>,
    ) {
        use chan_workspace::draft_hold;
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let events = Arc::new(Mutex::new(Vec::new()));
        let published = Arc::clone(&events);
        draft_hold::on_step(
            fx.workspace.drafts_dir(),
            draft_hold::DRAFT_SYNCING,
            move |dir| {
                let name = dir.file_name().unwrap().to_string_lossy().into_owned();
                published.lock().unwrap().push(format!("published {name}"));
                Ok(())
            },
        );
        let synced = Arc::clone(&events);
        draft_hold::on_step(
            fx.workspace.drafts_dir(),
            draft_hold::ROOT_SYNCING,
            move |_| {
                synced.lock().unwrap().push("synced".to_string());
                Ok(())
            },
        );
        let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
        let removed = Arc::clone(&events);
        let guard = stages::observe(move |at, rel, stage| {
            if at == root.as_path() && stage == Stage::Unlink {
                removed.lock().unwrap().push(format!("removed {rel}"));
            }
            Ok(())
        });
        (guard, events)
    }

    /// A record whose file is gone, with its journal of batches beside it:
    /// the open keeps the replayed text as a draft, published and synced
    /// before the record's removal is issued, and removes the record before
    /// the journal.
    #[tokio::test]
    async fn a_gone_files_draft_holds_the_replayed_text_and_is_synced_before_the_pair_goes() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_a_gone_files_pair(&fx, &["helloY!", "helloY!!"]).await;
        let (guard, events) = watch_draft_and_removals(&fx);
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        drop(guard);
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        let primary = fx.workspace.drafts_dir().join(draft).join("draft.md");
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY!!");
        assert_eq!(
            events.lock().unwrap().clone(),
            vec![
                "published recovered-a.md".to_string(),
                "synced".to_string(),
                "removed v1/documents/a.md.json".to_string(),
                "removed v1/documents/a.md.journal".to_string(),
            ]
        );
        assert!(!sidecar_record(&fx, "a.md").exists());
        assert!(!fx
            .workspace
            .paths()
            .editor_sessions
            .join("v1/documents/a.md.journal")
            .exists());
    }

    /// A draft another process left under the first name, holding this very
    /// text, is no proof: the open leaves it untouched, keeps the text under
    /// the next name, and removes the pair after its own draft's syncs.
    #[tokio::test]
    async fn a_found_draft_holding_the_text_is_left_and_the_next_name_is_taken() {
        let fx = fixture(&[("a.md", "hello")]);
        leave_a_gone_files_pair(&fx, &[]).await;
        let other = fx
            .workspace
            .create_draft("recovered-a.md", "draft.md", "helloY")
            .unwrap();
        let (guard, events) = watch_draft_and_removals(&fx);
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        drop(guard);
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        assert_eq!(draft, "recovered-a.md-2");
        let drafts = fx.workspace.drafts_dir();
        assert_eq!(
            std::fs::read_to_string(drafts.join("recovered-a.md-2/draft.md")).unwrap(),
            "helloY"
        );
        assert_eq!(
            (
                fx.workspace.draft_id("recovered-a.md").unwrap(),
                std::fs::read_to_string(drafts.join("recovered-a.md/draft.md")).unwrap()
            ),
            (other, "helloY".to_string()),
            "the found draft is untouched"
        );
        assert_eq!(
            events.lock().unwrap().clone(),
            vec![
                "published recovered-a.md-2".to_string(),
                "synced".to_string(),
                "removed v1/documents/a.md.json".to_string(),
                "removed v1/documents/a.md.journal".to_string(),
            ]
        );
    }

    /// The warning that a recovery became a conflict lasts while the conflict
    /// does: once the person resolves it, it is not a warning any more.
    #[tokio::test]
    async fn a_recovered_conflict_notice_ends_with_its_conflict() {
        let fx = fixture(&[("a.md", "one\n")]);
        leave_dirty_record(&fx, "a.md", json!([3, [0, " local"], 1])).await;
        fx.external_write("a.md", "one disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        assert_eq!(restarted.recovery_notices().len(), 1);
        let session = restarted.get("a.md").unwrap();
        assert_eq!(
            session
                .reload_from_disk(&fx.workspace, &Freezes::default(), &ChosenOver::UNNAMED)
                .await,
            Resolution::Resolved
        );
        assert_eq!(
            restarted.recovery_notices(),
            Vec::new(),
            "a resolved recovery is no longer a warning"
        );
    }

    /// A record whose path now runs through a file where a directory was
    /// names a file that cannot be: its file is gone as surely as a missing
    /// one, so its text becomes a draft and the record is removed, never left
    /// for opens that cannot load it.
    #[tokio::test]
    async fn the_open_keeps_a_record_under_a_parent_that_became_a_file_as_a_draft() {
        let fx = fixture(&[("sub/a.md", "hello")]);
        leave_dirty_record(&fx, "sub/a.md", json!([5, [0, "Y"]])).await;
        std::fs::remove_dir_all(fx.root.path().join("sub")).unwrap();
        std::fs::write(fx.root.path().join("sub"), "a file now").unwrap();
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let notices = restarted.recovery_notices();
        let [RecoveryNotice::Draft { draft, .. }] = notices.as_slice() else {
            panic!("one draft notice: {notices:?}");
        };
        let primary = fx.workspace.drafts_dir().join(draft).join("draft.md");
        assert_eq!(std::fs::read_to_string(primary).unwrap(), "helloY");
        assert_eq!(record_state(&fx, "sub/a.md"), None, "the record is removed");
    }

    /// The fence refuses a changed write that arrived at the very instant of
    /// a snapshot-serving attach, as one that arrived before it: a clock too
    /// coarse to tell the two apart costs a retry, never a doubled edit. A
    /// write that arrived after it is taken.
    #[tokio::test]
    async fn a_write_that_arrived_at_the_instant_of_an_attach_is_fenced() {
        let fx = fixture(&[("a.md", "hello")]);
        let (handle, mut frames) = attach(&fx, "a.md", "w1", None).await;
        drain(&mut frames);
        let session = handle.session();
        let (fence, version, token) = {
            let st = session.lock_state();
            (
                st.snapshot_fence.expect("a snapshot-serving attach"),
                st.version,
                st.flushed_mtime_ns,
            )
        };
        let arriving = |arrived: Instant| WritePreconditions {
            expected_mtime_ns: token,
            authority_version: Some(version),
            authority_epoch: Some(session.epoch.clone()),
            arrived: Some(arrived),
            ..WritePreconditions::default()
        };
        let at_the_instant = session
            .apply_http_replace(
                &fx.workspace,
                "c1",
                "helloY",
                arriving(fence),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        let after = session
            .apply_http_replace(
                &fx.workspace,
                "c1",
                "helloY",
                arriving(fence + Duration::from_nanos(1)),
                &Freezes::default(),
                Instant::now() + PUSH_RECORD_DEADLINE,
            )
            .await
            .unwrap();
        assert!(
            matches!(at_the_instant, HttpReplaceOutcome::Stale { .. }),
            "a write that arrived at the attach's instant is fenced"
        );
        assert!(
            matches!(after, HttpReplaceOutcome::Applied { .. }),
            "a write that arrived after it is taken"
        );
    }

    /// A record the open merges with an outside edit is rewritten for the
    /// merged state at the flusher's next tick, as the record of any session
    /// built from a record is: a crash after that tick recovers the merge,
    /// not the record's older text.
    #[tokio::test]
    async fn the_open_updates_the_record_of_a_merge_it_made() {
        let fx = fixture(&[("a.md", "alpha\nbeta\ngamma\n")]);
        leave_dirty_record(&fx, "a.md", json!([5, [0, " local"], 12])).await;
        fx.external_write("a.md", "alpha\nbeta\ngamma disk\n");
        let restarted = Arc::new(DocRegistry::new());
        load_on_blocking(&restarted, &fx.workspace).await;
        let session = restarted.get("a.md").expect("a loaded session");
        assert_eq!(
            session.http_read_view().content,
            "alpha local\nbeta\ngamma disk\n",
            "the open merged"
        );
        session.persist_pending_recovery(&fx.workspace).await;
        let record: Value =
            serde_json::from_slice(&std::fs::read(sidecar_record(&fx, "a.md")).unwrap()).unwrap();
        assert_eq!(record["authority"], "alpha local\nbeta\ngamma disk\n");
    }

    // ---- the load of a pair: its job, its lock, what it tells ------------

    mod pair_load {
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};

        /// A journal id no record of these tests names.
        const OTHER_ID: &str = "fedcba9876543210fedcba9876543210";

        /// A hold on the first reach of one stage of a record store's
        /// durable operations: the stage says it is there and waits for its
        /// release, within ten seconds, so a test that never releases it
        /// still ends. Every later reach passes. From the hold on, the reads
        /// of one file of the store are counted.
        pub(super) struct StageHold {
            entered: std::sync::mpsc::Receiver<()>,
            release: std::sync::mpsc::Sender<()>,
            reads: Arc<AtomicUsize>,
            _observing: stages::Observing,
        }

        impl StageHold {
            /// Hold the first reach of `stage` named `rel` in `fx`'s record
            /// store, and count the reads of `read` from then on.
            pub(super) fn new(
                fx: &Fixture,
                stage: Stage,
                rel: &'static str,
                read: &'static str,
            ) -> Self {
                let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
                let (entered_tx, entered) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let (entered_tx, released) = (Mutex::new(entered_tx), Mutex::new(released));
                let held = AtomicBool::new(false);
                let reads = Arc::new(AtomicUsize::new(0));
                let counted = Arc::clone(&reads);
                let observing = stages::observe(move |at, named, reached| {
                    if at != root.as_path() {
                        return Ok(());
                    }
                    if reached == Stage::ReadOpen && named == read && held.load(Ordering::SeqCst) {
                        counted.fetch_add(1, Ordering::SeqCst);
                    }
                    if reached == stage && named == rel && !held.swap(true, Ordering::SeqCst) {
                        let _ = entered_tx.lock().unwrap().send(());
                        let _ = released
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(10));
                    }
                    Ok(())
                });
                Self {
                    entered,
                    release,
                    reads,
                    _observing: observing,
                }
            }

            /// Whether the stage was reached within ten seconds. It blocks
            /// the calling worker, so a test that uses it runs on a
            /// multi-threaded runtime.
            pub(super) fn entered(&self) -> bool {
                tokio::task::block_in_place(|| {
                    self.entered.recv_timeout(Duration::from_secs(10)).is_ok()
                })
            }

            /// How many reads of the counted file opened since the hold.
            fn reads(&self) -> usize {
                self.reads.load(Ordering::SeqCst)
            }

            pub(super) fn release(&self) {
                let _ = self.release.send(());
            }
        }

        /// Where `path`'s journal is in `fx`'s record store.
        pub(super) fn journal_file(fx: &Fixture, path: &str) -> std::path::PathBuf {
            fx.workspace
                .paths()
                .editor_sessions
                .join(format!("v1/documents/{path}.journal"))
        }

        /// Put `bytes` at `path`'s journal's name in `fx`'s record store, as
        /// the journal's writer does.
        fn put_journal(fx: &Fixture, path: &str, bytes: &[u8]) {
            let made = fx
                .workspace
                .editor_sessions()
                .unwrap()
                .create_exclusive(&format!("v1/documents/{path}.journal"), bytes);
            assert!(
                matches!(made, chan_workspace::sidecar_store::Outcome::Done(_)),
                "{made:?}"
            );
        }

        /// The text an attach of `path` through `registry` serves, or why it
        /// was refused.
        fn attach_task(
            registry: &Arc<DocRegistry>,
            workspace: &Arc<Workspace>,
            path: &'static str,
            window: &'static str,
        ) -> tokio::task::JoinHandle<Result<String, String>> {
            let (registry, workspace) = (Arc::clone(registry), Arc::clone(workspace));
            tokio::spawn(async move {
                registry
                    .attach(&workspace, path, window, None)
                    .await
                    .map(|handle| handle.session().authority_view().0)
                    .map_err(|error| error.to_string())
            })
        }

        /// A load of `a.md` in `fx` that `start` spawns is held in its job at
        /// `hold` and its caller cancelled. A second attach of the path does
        /// not pass the path's lock while that job runs and makes no read of
        /// the store meanwhile. Answers what the second attach serves once the
        /// job is released.
        async fn a_second_attach_once_a_cancelled_loads_job_ends(
            fx: &Fixture,
            hold: StageHold,
            start: impl FnOnce(Arc<DocRegistry>, Arc<Workspace>) -> tokio::task::JoinHandle<()>,
        ) -> Result<String, String> {
            let restarted = Arc::new(DocRegistry::new());
            let first = start(Arc::clone(&restarted), Arc::clone(&fx.workspace));
            assert!(hold.entered(), "the first load's job reached the hold");
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            let second = attach_task(&restarted, &fx.workspace, "a.md", "w-second");
            tokio::time::sleep(Duration::from_millis(300)).await;
            let meanwhile = (second.is_finished(), hold.reads());
            hold.release();
            let served = tokio::time::timeout(GATE_BOUND, second)
                .await
                .expect("the second attach ended")
                .unwrap();
            assert_eq!(
                meanwhile,
                (false, 0),
                "(finished, store reads) of the second attach while the first load's job ran"
            );
            served
        }

        /// A dirty record of `a.md` with a void journal beside it, and a
        /// hold of a load's job at that journal's removal.
        async fn a_pair_with_a_void_journal(fx: &Fixture) -> StageHold {
            leave_dirty_record(fx, "a.md", json!([5, [0, "Y"]])).await;
            put_journal(fx, "a.md", &journal::start(OTHER_ID, 1).unwrap());
            StageHold::new(
                fx,
                Stage::Unlink,
                "v1/documents/a.md.journal",
                "v1/documents/a.md.json",
            )
        }

        fn spawn_attach(
            registry: Arc<DocRegistry>,
            workspace: Arc<Workspace>,
        ) -> tokio::task::JoinHandle<()> {
            tokio::spawn(async move {
                let _ = registry.attach(&workspace, "a.md", "w-first", None).await;
            })
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_attachs_job_holds_its_paths_lock_until_its_last_write() {
            let fx = fixture(&[("a.md", "hello")]);
            let hold = a_pair_with_a_void_journal(&fx).await;
            let served =
                a_second_attach_once_a_cancelled_loads_job_ends(&fx, hold, spawn_attach).await;
            assert_eq!(served.as_deref(), Ok("helloY"));
            assert!(
                !journal_file(&fx, "a.md").exists(),
                "the first load's job removed the void journal"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_opens_job_holds_its_paths_lock_until_its_last_write() {
            let fx = fixture(&[("a.md", "hello")]);
            let hold = a_pair_with_a_void_journal(&fx).await;
            let served = a_second_attach_once_a_cancelled_loads_job_ends(
                &fx,
                hold,
                |registry, workspace| {
                    tokio::spawn(async move { registry.load_recoveries(&workspace).await })
                },
            )
            .await;
            assert_eq!(served.as_deref(), Ok("helloY"));
            assert!(
                !journal_file(&fx, "a.md").exists(),
                "the first load's job removed the void journal"
            );
        }

        /// An attach held in its job before the publication of its merge's
        /// record, its caller cancelled: the second attach waits for that
        /// job, then serves what it published, at the merge's version.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_cancelled_attach_held_at_its_merges_record_holds_its_paths_lock() {
            let fx = fixture(&[("a.md", MERGE_DISK)]);
            put_merge_pair(&fx, "a.md");
            let hold = StageHold::new(
                &fx,
                Stage::PublishStart,
                "v1/documents/a.md.json",
                "v1/documents/a.md.json",
            );
            let served =
                a_second_attach_once_a_cancelled_loads_job_ends(&fx, hold, spawn_attach).await;
            assert_eq!(served.as_deref(), Ok(MERGED));
            assert_eq!(
                record_on_disk(&fx, "a.md"),
                (
                    Some(MERGED.to_string()),
                    Some(MERGE_DISK.to_string()),
                    Some(3)
                ),
                "the first load's job published the merge's record"
            );
        }

        /// A load whose caller is cancelled after its job kept a gone file's
        /// text as a draft tells of that draft all the same: the next load
        /// finds no pair to tell of.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_draft_kept_by_a_load_whose_caller_is_cancelled_is_told_of() {
            let fx = fixture(&[("a.md", "hello")]);
            leave_dirty_record(&fx, "a.md", json!([5, [0, "Y"]])).await;
            std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
            let hold = StageHold::new(
                &fx,
                Stage::Unlink,
                "v1/documents/a.md.json",
                "v1/documents/a.md.json",
            );
            let restarted = Arc::new(DocRegistry::new());
            let loader = {
                let (registry, workspace) = (Arc::clone(&restarted), Arc::clone(&fx.workspace));
                tokio::spawn(async move { registry.load_recoveries(&workspace).await })
            };
            assert!(
                hold.entered(),
                "the load's job reached the record's removal after the draft"
            );
            loader.abort();
            assert!(loader.await.unwrap_err().is_cancelled());
            hold.release();
            let ended = tokio::time::timeout(GATE_BOUND, restarted.path_locks().lock("a.md")).await;
            assert!(ended.is_ok(), "the load's job let its path go");
            drop(ended);
            let notices = restarted.recovery_notices();
            assert!(
                matches!(
                    notices.as_slice(),
                    [RecoveryNotice::Draft { path, draft, .. }]
                        if path == "a.md" && draft == "recovered-a.md"
                ),
                "{notices:?}"
            );
        }

        /// The id of the journal the records of these tests name.
        pub(super) const ID: &str = "0123456789abcdef0123456789abcdef";

        /// A document's record of `path` at version 1 holding `authority`
        /// over `baseline`, under `write_budget`, in `lifecycle`, naming the
        /// journal [`ID`].
        pub(super) fn record_of(
            path: &str,
            authority: &str,
            baseline: &str,
            write_budget: u64,
            lifecycle: RecoveryState,
        ) -> RecoveryRecord {
            RecoveryRecord::new(
                RecoveryKind::Document,
                path.to_string(),
                RecoveryAuthority {
                    content: authority.to_string(),
                    version: 1,
                    write_budget,
                    flushed_mtime_ns: None,
                },
                RecoveryBaseline {
                    content: baseline.to_string(),
                    content_hash: content_hash(baseline),
                    mtime_ns: None,
                    authority_version: 0,
                },
                lifecycle,
            )
            .with_journal(ID.to_string())
        }

        /// The lifecycle of a record at `version` in conflict with a file
        /// holding `disk`, over `baseline`.
        pub(super) fn conflicted(baseline: &str, disk: &str, version: u64) -> RecoveryState {
            RecoveryState::Conflicted {
                conflict: RecoveryConflict {
                    id: "doc-7".to_string(),
                    baseline_version: content_hash(baseline),
                    disk_version: content_hash(disk),
                    authority_version: version,
                    disk_mtime_ns: None,
                },
            }
        }

        /// The journal of `record`, one batch for each of `texts` in turn,
        /// and where each batch's frame starts.
        pub(super) fn journal_of(record: &RecoveryRecord, texts: &[&str]) -> (Vec<u8>, Vec<usize>) {
            let version = record.authority.version;
            let mut bytes = journal::start(ID, version).unwrap();
            let mut starts = Vec::new();
            let mut previous = record.authority.content.clone();
            for (n, next) in texts.iter().enumerate() {
                starts.push(bytes.len());
                let update = UpdateJson {
                    client_id: format!("c{n}"),
                    changes: changes::replace_diff(&previous, next),
                };
                bytes.extend(journal::batch_frame(version + n as u64, &[update], next).unwrap());
                previous = next.to_string();
            }
            (bytes, starts)
        }

        /// Put `record` and, beside it, `journal` in `fx`'s record store, as
        /// their writers do.
        pub(super) fn put_pair(fx: &Fixture, record: &RecoveryRecord, journal: Option<&[u8]>) {
            let stored = recovery::store_reported(&fx.workspace, record);
            assert!(
                matches!(stored, chan_workspace::sidecar_store::Outcome::Done(())),
                "{stored:?}"
            );
            if let Some(bytes) = journal {
                put_journal(fx, &record.path, bytes);
            }
        }

        /// Whether `path`'s record and its journal are at their names.
        fn pair_at(fx: &Fixture, path: &str) -> (bool, bool) {
            (
                sidecar_record(fx, path).exists(),
                journal_file(fx, path).exists(),
            )
        }

        /// Fail the first reach of `stage` named `rel` in `fx`'s record
        /// store, counting the failures.
        pub(super) fn fail_stage(
            fx: &Fixture,
            stage: Stage,
            rel: &'static str,
        ) -> (stages::Observing, Arc<AtomicUsize>) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let fired = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&fired);
            let observing = stages::observe(move |at, named, reached| {
                if at == root.as_path()
                    && named == rel
                    && reached == stage
                    && seen.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return Err(std::io::Error::other("injected failure"));
                }
                Ok(())
            });
            (observing, fired)
        }

        /// What an attach of `path` through `registry` answers: the text it
        /// serves, or its refusal, `not found` for a file that is gone.
        async fn attached_text(
            registry: &Arc<DocRegistry>,
            workspace: &Arc<Workspace>,
            path: &str,
        ) -> Result<String, String> {
            match registry.attach(workspace, path, "w1", None).await {
                Ok(handle) => Ok(handle.session().authority_view().0),
                Err(AttachError::Workspace(ChanError::NotFound(_))) => Err("not found".into()),
                Err(error) => Err(error.to_string()),
            }
        }

        /// The session of `path` an attach through `registry` builds, or the
        /// open's, which it loads.
        async fn loaded(
            fx: &Fixture,
            registry: &Arc<DocRegistry>,
            path: &str,
            open: bool,
        ) -> Arc<DocSession> {
            if open {
                load_on_blocking(registry, &fx.workspace).await;
                return registry.get(path).expect("the open loads the pair");
            }
            let handle = registry
                .attach(&fx.workspace, path, "w1", None)
                .await
                .expect("the pair attaches");
            Arc::clone(handle.session())
        }

        /// The names of the files set aside for documents in `fx`'s store.
        pub(super) fn set_aside(fx: &Fixture) -> Vec<String> {
            let dir = fx
                .workspace
                .paths()
                .editor_sessions
                .join("unusable/documents");
            match std::fs::read_dir(dir) {
                Ok(entries) => entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect(),
                Err(_) => Vec::new(),
            }
        }

        /// A journal whose last frame is torn loads every batch before it,
        /// at an attach and at an open, and sets nothing aside and tells of
        /// nothing.
        #[tokio::test]
        async fn a_journal_with_a_torn_end_loads_every_batch_before_it_and_tells_nothing() {
            for open in [false, true] {
                let fx = fixture(&[("a.md", "hello")]);
                let record = record_of(
                    "a.md",
                    "hello",
                    "hello",
                    TEXT_WRITE_LIMIT,
                    RecoveryState::Dirty,
                );
                let (journal, starts) = journal_of(&record, &["hello!", "hello!!", "hello!!!"]);
                put_pair(&fx, &record, Some(&journal[..starts[2] + 5]));
                let registry = Arc::new(DocRegistry::new());
                let session = loaded(&fx, &registry, "a.md", open).await;
                let (text, version) = {
                    let st = session.lock_state();
                    (st.text.clone(), st.version)
                };
                assert_eq!((text.as_str(), version), ("hello!!", 3), "open: {open}");
                assert_eq!(
                    (registry.recovery_notices(), set_aside(&fx)),
                    (Vec::new(), Vec::<String>::new()),
                    "open: {open}"
                );
            }
        }

        /// A 3 MiB document's record with a small batch after it, whose text
        /// is past the hashed limit and carries no hash: an attach serves the
        /// batch's text and sets nothing aside.
        #[tokio::test]
        async fn a_3_mib_documents_pair_with_a_small_batch_serves_the_batch() {
            let text = format!("{}\n", "a".repeat(3 * 1024 * 1024 - 1));
            let edited = format!("b{}", &text[1..]);
            let fx = fixture(&[]);
            std::fs::write(fx.root.path().join("a.md"), &text).unwrap();
            let budget = semantic_write_budget(Some(text.len() as u64));
            let record = record_of("a.md", &text, &text, budget, RecoveryState::Dirty);
            let (journal, _) = journal_of(&record, &[edited.as_str()]);
            put_pair(&fx, &record, Some(&journal));
            let registry = Arc::new(DocRegistry::new());
            let session = loaded(&fx, &registry, "a.md", false).await;
            let (served, version) = {
                let st = session.lock_state();
                (st.text == edited, st.version)
            };
            assert_eq!((served, version), (true, 2), "(the batch's text, version)");
            assert_eq!(
                (registry.recovery_notices(), set_aside(&fx)),
                (Vec::new(), Vec::<String>::new())
            );
        }

        /// A conflicted record with two batches after it attaches in conflict
        /// at the head's version: its text the head's, its conflict naming
        /// that version, the record's baseline and the file, which is left as
        /// it is.
        #[tokio::test]
        async fn a_conflicted_pair_attaches_in_conflict_at_the_heads_version() {
            let fx = fixture(&[("a.md", "one disk\n")]);
            let record = record_of(
                "a.md",
                "one local\n",
                "one\n",
                TEXT_WRITE_LIMIT,
                conflicted("one\n", "one disk\n", 1),
            );
            let (journal, _) = journal_of(&record, &["one local!\n", "one local!!\n"]);
            put_pair(&fx, &record, Some(&journal));
            let registry = Arc::new(DocRegistry::new());
            let mut handle = registry
                .attach(&fx.workspace, "a.md", "w1", None)
                .await
                .expect("the pair attaches");
            let snapshot = drain(&mut handle.take_frames()).remove(0);
            let conflict = match &handle.session().lock_state().session_state {
                SessionState::Conflicted(conflict) => Some((
                    conflict.authority_version,
                    conflict.baseline_version,
                    conflict.disk_version,
                )),
                _ => None,
            };
            assert_eq!(
                (
                    snapshot["doc"].as_str(),
                    snapshot["version"].as_u64(),
                    snapshot["conflicted"].as_bool()
                ),
                (Some("one local!!\n"), Some(3), Some(true)),
                "{snapshot}"
            );
            assert_eq!(
                conflict,
                Some((3, content_hash("one\n"), content_hash("one disk\n")))
            );
            assert_eq!(fx.workspace.read_text("a.md").unwrap(), "one disk\n");
        }

        /// A record the previous release wrote, which names no journal and
        /// holds no intent, loads as before, at an attach and at an open: its
        /// text, at its version, dirty over its baseline.
        #[tokio::test]
        async fn a_record_the_previous_release_wrote_loads_as_before() {
            for open in [false, true] {
                let fx = fixture(&[("a.md", "hello")]);
                let written = json!({
                    "format": 1, "kind": "document", "path": "a.md",
                    "authority": "helloY", "authority_version": 1,
                    "write_budget": TEXT_WRITE_LIMIT, "flushed_mtime_ns": null,
                    "baseline": {"content": "hello", "content_hash": content_hash("hello"),
                                 "mtime_ns": null, "authority_version": 0},
                    "lifecycle": {"state": "dirty"},
                });
                fx.workspace
                    .editor_sessions()
                    .unwrap()
                    .write_atomic_stream(
                        "v1/documents/a.md.json",
                        chan_workspace::AtomicWriteKind::Bytes,
                        |sink| sink.write_chunk(written.to_string().as_bytes()),
                    )
                    .unwrap();
                let registry = Arc::new(DocRegistry::new());
                let session = loaded(&fx, &registry, "a.md", open).await;
                let st = session.lock_state();
                assert_eq!(
                    (st.text.as_str(), st.version, st.session_state.is_dirty()),
                    ("helloY", 1, true),
                    "open: {open}"
                );
            }
        }

        /// A clean record and a removed one hold nothing a file lacks: the
        /// open and an attach each sweep it, record and a void journal
        /// beside it, build nothing from it and tell of nothing. Over a file
        /// that is gone the attach answers not found, and over a present one
        /// it opens from the file.
        #[tokio::test]
        async fn a_clean_or_removed_record_is_swept_by_both_loaders_and_built_from_by_neither() {
            for state in [RecoveryState::Clean, RecoveryState::Removed] {
                for present in [true, false] {
                    for open in [true, false] {
                        let label = format!("{state:?}, file present: {present}, open: {open}");
                        let files: &[(&str, &str)] = if present {
                            &[("a.md", "file text")]
                        } else {
                            &[]
                        };
                        let fx = fixture(files);
                        let record = record_of(
                            "a.md",
                            "record text",
                            "record text",
                            TEXT_WRITE_LIMIT,
                            state.clone(),
                        );
                        let journal = journal::start(OTHER_ID, 1).unwrap();
                        put_pair(&fx, &record, Some(&journal));
                        let registry = Arc::new(DocRegistry::new());
                        let served = if open {
                            load_on_blocking(&registry, &fx.workspace).await;
                            registry
                                .get("a.md")
                                .map(|session| session.authority_view().0)
                                .ok_or_else(|| "no session".to_string())
                        } else {
                            attached_text(&registry, &fx.workspace, "a.md").await
                        };
                        let expected = match (open, present) {
                            (true, _) => Err("no session".to_string()),
                            (false, true) => Ok("file text".to_string()),
                            (false, false) => Err("not found".to_string()),
                        };
                        assert_eq!(served, expected, "{label}");
                        assert_eq!(
                            pair_at(&fx, "a.md"),
                            (false, false),
                            "{label}: the pair is swept"
                        );
                        assert_eq!(registry.recovery_notices(), Vec::new(), "{label}");
                    }
                }
            }
        }

        /// A clean record whose removal fails at an attach: over a present
        /// file the attach opens from it and the flusher's next tick removes
        /// the record; over a file that is gone it answers not found and the
        /// record is left.
        #[tokio::test]
        async fn a_clean_record_whose_sweep_fails_at_an_attach_is_left_for_the_tick() {
            for present in [true, false] {
                let files: &[(&str, &str)] = if present {
                    &[("a.md", "file text")]
                } else {
                    &[]
                };
                let fx = fixture(files);
                let record = record_of(
                    "a.md",
                    "record text",
                    "record text",
                    TEXT_WRITE_LIMIT,
                    RecoveryState::Clean,
                );
                put_pair(&fx, &record, None);
                let (failing, fired) = fail_stage(&fx, Stage::Unlink, "v1/documents/a.md.json");
                let registry = Arc::new(DocRegistry::new());
                let served = attached_text(&registry, &fx.workspace, "a.md").await;
                drop(failing);
                assert_eq!(
                    fired.load(Ordering::SeqCst),
                    1,
                    "present: {present}: the hook fired"
                );
                assert!(
                    sidecar_record(&fx, "a.md").exists(),
                    "present: {present}: the record whose removal failed is left"
                );
                if !present {
                    assert_eq!(served, Err("not found".to_string()));
                    continue;
                }
                assert_eq!(served, Ok("file text".to_string()));
                registry.flush_pass(&fx.workspace, &fx.self_writes).await;
                assert!(
                    !sidecar_record(&fx, "a.md").exists(),
                    "the flusher's tick removes the record"
                );
            }
        }

        /// A merge at load whose result and the file it takes as its baseline
        /// are past what a record can hold, in its worst shape, though within
        /// the file's write budget, is not taken: the record enters the
        /// conflict with the file, and the attach succeeds.
        #[tokio::test]
        async fn a_load_time_merge_that_is_not_admitted_enters_the_conflict() {
            let disk = format!("{}\na\nb\n", "\u{1}".repeat(4608 * 1024));
            let fx = fixture(&[]);
            std::fs::write(fx.root.path().join("a.md"), &disk).unwrap();
            let record = record_of(
                "a.md",
                "a\n",
                "a\nb\n",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            put_pair(&fx, &record, None);
            let registry = Arc::new(DocRegistry::new());
            let mut handle = registry
                .attach(&fx.workspace, "a.md", "w1", None)
                .await
                .expect("the attach succeeds");
            let snapshot = drain(&mut handle.take_frames()).remove(0);
            assert_eq!(
                (
                    snapshot["doc"].as_str().map(str::len),
                    snapshot["conflicted"].as_bool()
                ),
                (Some(2), Some(true)),
                "(the served text's length, conflicted)"
            );
            assert_eq!(handle.session().authority_view().0, "a\n");
            assert!(
                std::fs::read_to_string(fx.root.path().join("a.md")).unwrap() == disk,
                "the file is left"
            );
        }

        /// A file a session would be built from with no pair, whose record
        /// would not fit in its worst shape, refuses the attach
        /// `RecordTooLarge`: with no record, and after a sweep of a clean
        /// record beside it.
        #[tokio::test]
        async fn an_attach_refuses_a_file_it_cannot_admit_with_no_record_or_after_a_sweep() {
            let text = "\u{1}".repeat(5 * 1024 * 1024);
            for swept in [false, true] {
                let fx = fixture(&[]);
                std::fs::write(fx.root.path().join("big.md"), &text).unwrap();
                if swept {
                    let record =
                        record_of("big.md", "c", "c", TEXT_WRITE_LIMIT, RecoveryState::Clean);
                    put_pair(&fx, &record, None);
                }
                let registry = Arc::new(DocRegistry::new());
                let refused = registry.attach(&fx.workspace, "big.md", "w1", None).await;
                assert!(
                    matches!(refused, Err(AttachError::RecordTooLarge)),
                    "swept: {swept}: {:?}",
                    refused.err()
                );
                assert!(registry.get("big.md").is_none(), "swept: {swept}");
                assert!(
                    !sidecar_record(&fx, "big.md").exists(),
                    "swept: {swept}: no record is left"
                );
            }
        }

        /// A loaded record whose text, or whose baseline, a record holding it
        /// over itself could not fit in its worst shape: no session is built
        /// from it, its text is kept as a draft, the pair goes once the draft
        /// is proven, and the attach opens from the file.
        #[tokio::test]
        async fn a_pair_whose_text_or_baseline_is_not_admitted_is_kept_as_a_draft() {
            // Each quote escapes to two bytes, so one copy fits the record and
            // two do not.
            let big = "\"".repeat(13 * 1024 * 1024);
            for (label, authority, baseline) in [
                ("text", big.as_str(), "disk"),
                ("baseline", "disk!", big.as_str()),
            ] {
                let fx = fixture(&[("a.md", "disk")]);
                let record = record_of(
                    "a.md",
                    authority,
                    baseline,
                    14 * 1024 * 1024,
                    RecoveryState::Dirty,
                );
                put_pair(&fx, &record, None);
                let registry = Arc::new(DocRegistry::new());
                let served = attached_text(&registry, &fx.workspace, "a.md").await;
                assert!(
                    served.as_deref() == Ok("disk"),
                    "{label}: built from the file, not {:?}",
                    served.map(|text| text.len())
                );
                let notices = registry.recovery_notices();
                let [RecoveryNotice::Draft { path, draft, .. }] = notices.as_slice() else {
                    panic!("{label}: one draft notice: {notices:?}");
                };
                let kept =
                    std::fs::read_to_string(fx.workspace.drafts_dir().join(draft).join("draft.md"))
                        .unwrap();
                assert_eq!(
                    (path.as_str(), kept == authority),
                    ("a.md", true),
                    "{label}"
                );
                assert_eq!(
                    pair_at(&fx, "a.md"),
                    (false, false),
                    "{label}: the pair goes"
                );
            }
        }

        /// A pair that settles clean, its file holding its text, takes the
        /// file's write budget: a record of a 4 MiB budget over a 3 MiB file
        /// attaches with the 3 MiB file's, so a push past the file's size is
        /// refused rather than acknowledged and never written.
        #[tokio::test]
        async fn a_pair_that_settles_clean_takes_its_files_write_budget() {
            let text = format!("{}\n", "a".repeat(3 * 1024 * 1024 - 1));
            let fx = fixture(&[]);
            std::fs::write(fx.root.path().join("a.md"), &text).unwrap();
            let record = record_of("a.md", &text, "base", 4 * 1024 * 1024, RecoveryState::Dirty);
            put_pair(&fx, &record, None);
            let registry = Arc::new(DocRegistry::new());
            let handle = registry
                .attach(&fx.workspace, "a.md", "w1", None)
                .await
                .expect("the pair attaches");
            let (budget, clean, version) = {
                let st = handle.session().lock_state();
                (
                    st.write_budget,
                    matches!(st.session_state, SessionState::Clean),
                    st.version,
                )
            };
            assert_eq!(
                (budget, clean),
                (semantic_write_budget(Some(text.len() as u64)), true),
                "(write budget, clean)"
            );
            let grown = handle
                .push(
                    Ok(&fx.workspace),
                    version,
                    None,
                    vec![update("c1", json!([text.len(), [0, "x"]]))],
                )
                .await;
            assert!(grown.is_err(), "a push past the file's size is refused");
        }

        /// The record base, the file and the merged text of a pair whose
        /// replayed head ([`put_merge_pair`]) merges with the file into a text
        /// neither holds.
        const MERGE_BASE: &str = "alpha\nbeta\ngamma\n";
        pub(super) const MERGE_DISK: &str = "alpha\nbeta\ngamma disk\n";
        const MERGED: &str = "alpha local!\nbeta\ngamma disk\n";

        /// Put a dirty record of `path` over [`MERGE_BASE`] at version 1 and
        /// its journal of one batch, so the head is at version 2 and a merge
        /// with [`MERGE_DISK`] at 3. Answers the two files' bytes.
        pub(super) fn put_merge_pair(fx: &Fixture, path: &str) -> (Vec<u8>, Vec<u8>) {
            let record = record_of(
                path,
                "alpha local\nbeta\ngamma\n",
                MERGE_BASE,
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            let (journal, _) = journal_of(&record, &["alpha local!\nbeta\ngamma\n"]);
            put_pair(fx, &record, Some(&journal));
            (std::fs::read(sidecar_record(fx, path)).unwrap(), journal)
        }

        /// The text, the baseline's text and the version of `path`'s record
        /// in `fx`'s store.
        fn record_on_disk(
            fx: &Fixture,
            path: &str,
        ) -> (Option<String>, Option<String>, Option<u64>) {
            let Ok(bytes) = std::fs::read(sidecar_record(fx, path)) else {
                return (None, None, None);
            };
            let record: Value = serde_json::from_slice(&bytes).unwrap();
            (
                record["authority"].as_str().map(str::to_string),
                record["baseline"]["content"].as_str().map(str::to_string),
                record["authority_version"].as_u64(),
            )
        }

        /// A merge at load is served only once its record is published:
        /// while the publication is held, no attach completes and no session
        /// of the path is in the registry, so a read of the path is answered
        /// from the file, which is as it was. Released, the attach serves the
        /// merged text and the store holds its record; the old journal, void,
        /// is gone.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_merge_at_load_is_served_only_once_its_record_is_published() {
            let fx = fixture(&[("a.md", MERGE_DISK)]);
            put_merge_pair(&fx, "a.md");
            let hold = StageHold::new(
                &fx,
                Stage::PublishStart,
                "v1/documents/a.md.json",
                "v1/documents/a.md.json",
            );
            let registry = Arc::new(DocRegistry::new());
            let attach = attach_task(&registry, &fx.workspace, "a.md", "w1");
            let entered = hold.entered();
            let meanwhile = (
                attach.is_finished(),
                registry.get("a.md").is_some(),
                fx.workspace.read_text("a.md").unwrap(),
            );
            hold.release();
            let served = tokio::time::timeout(GATE_BOUND, attach)
                .await
                .expect("the attach ended")
                .unwrap();
            assert_eq!(
                (entered, meanwhile),
                (true, (false, false, MERGE_DISK.to_string())),
                "(the publication was reached, (the attach completed, a session is in the \
                 registry, the file))"
            );
            assert_eq!(served.as_deref(), Ok(MERGED));
            assert_eq!(
                record_on_disk(&fx, "a.md"),
                (
                    Some(MERGED.to_string()),
                    Some(MERGE_DISK.to_string()),
                    Some(3)
                )
            );
            assert!(
                !journal_file(&fx, "a.md").exists(),
                "the void journal is removed"
            );
        }

        /// A merge's record whose publication is `NotDone` refuses the
        /// attach: no session is installed, and the pair and the file are as
        /// they were, byte for byte.
        #[tokio::test]
        async fn a_merge_whose_record_is_not_done_refuses_the_attach_and_changes_nothing() {
            let fx = fixture(&[("a.md", MERGE_DISK)]);
            let (record, journal) = put_merge_pair(&fx, "a.md");
            let (failing, fired) = fail_stage(&fx, Stage::PublishStart, "v1/documents/a.md.json");
            let registry = Arc::new(DocRegistry::new());
            let attached = attached_text(&registry, &fx.workspace, "a.md").await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            assert!(attached.is_err(), "{attached:?}");
            assert!(registry.get("a.md").is_none());
            assert_eq!(
                (
                    std::fs::read(sidecar_record(&fx, "a.md")).ok(),
                    std::fs::read(journal_file(&fx, "a.md")).ok(),
                    std::fs::read(fx.root.path().join("a.md")).unwrap(),
                ),
                (Some(record), Some(journal), MERGE_DISK.as_bytes().to_vec())
            );
        }

        /// A merge's record whose publication is `Unknown` after its rename:
        /// the attach is refused and no session is installed, the store holds
        /// the new record whole, and the next load serves the merged text at
        /// the version one merge takes.
        #[tokio::test]
        async fn a_merge_whose_record_is_unknown_refuses_the_attach_and_the_next_load_serves_it() {
            let fx = fixture(&[("a.md", MERGE_DISK)]);
            put_merge_pair(&fx, "a.md");
            let (failing, fired) = fail_stage(&fx, Stage::PublishEnd, "v1/documents/a.md.json");
            let registry = Arc::new(DocRegistry::new());
            let attached = attached_text(&registry, &fx.workspace, "a.md").await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            assert!(attached.is_err(), "{attached:?}");
            assert!(registry.get("a.md").is_none());
            assert_eq!(
                record_on_disk(&fx, "a.md"),
                (
                    Some(MERGED.to_string()),
                    Some(MERGE_DISK.to_string()),
                    Some(3)
                ),
                "the new record, whole"
            );
            let session = loaded(&fx, &registry, "a.md", false).await;
            let st = session.lock_state();
            assert_eq!((st.text.as_str(), st.version), (MERGED, 3));
        }

        /// Copy the tree at `from` into `to`, a plain recursive copy.
        pub(super) fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                let target = to.join(entry.file_name());
                if kind.is_dir() {
                    copy_tree(&entry.path(), &target);
                } else if kind.is_file() {
                    std::fs::copy(entry.path(), &target).unwrap();
                }
            }
        }

        /// After a load that merged, a load over a plain copy of the
        /// workspace and its record store, by a fresh registry, serves the
        /// merged text at the first merge's version and merges nothing again.
        #[tokio::test]
        async fn a_copy_taken_after_a_merge_at_load_serves_it_with_no_second_merge() {
            let path = "merged-once.md";
            let fx = fixture(&[(path, MERGE_DISK)]);
            put_merge_pair(&fx, path);
            let merges = load_merges::watch(path);
            let first = loaded(&fx, &Arc::new(DocRegistry::new()), path, false).await;
            assert_eq!(first.authority_view().0, MERGED, "fixture: the load merged");
            let copy = fixture(&[]);
            std::fs::copy(fx.root.path().join(path), copy.root.path().join(path)).unwrap();
            copy_tree(
                &fx.workspace.paths().editor_sessions,
                &copy.workspace.paths().editor_sessions,
            );
            let again = loaded(&copy, &Arc::new(DocRegistry::new()), path, false).await;
            let (text, version) = {
                let st = again.lock_state();
                (st.text.clone(), st.version)
            };
            assert_eq!(
                (text.as_str(), version, merges.try_iter().count()),
                (MERGED, 3, 1),
                "(text, version, merges made)"
            );
        }

        /// Put a dirty record of `sub/a.md` and its journal of one batch,
        /// which makes `hello!`, the text the file holds: a pair that
        /// settles clean.
        #[cfg(unix)]
        fn put_clean_pair(fx: &Fixture) {
            let record = record_of(
                "sub/a.md",
                "hello",
                "base",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            let (journal, _) = journal_of(&record, &["hello!"]);
            put_pair(fx, &record, Some(&journal));
        }

        /// The observers of [`watch_syncs_and_removals`], each unregistered
        /// when it drops.
        #[cfg(unix)]
        type Watching = (
            chan_workspace::fs_ops::durability_hooks::ObserverGuard,
            stages::Observing,
        );

        /// Record, in order, the syncs of `sub/a.md` in `fx`, of `sub` and of
        /// the workspace's root, failing the file's where `fail` says so, and
        /// every removal in `fx`'s record store.
        #[cfg(unix)]
        fn watch_syncs_and_removals(
            fx: &Fixture,
            fail: bool,
        ) -> (Watching, Arc<Mutex<Vec<String>>>) {
            use chan_workspace::fs_ops::durability_hooks::{self, Op};
            let root = fx.root.path();
            let file = durability_hooks::node(&root.join("sub/a.md")).unwrap();
            let folder = durability_hooks::node(&root.join("sub")).unwrap();
            let top = durability_hooks::node(root).unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let synced = Arc::clone(&events);
            let syncs = durability_hooks::observe(move |op| {
                let name = match op {
                    Op::SyncFile(node) if *node == file => "sync file",
                    Op::SyncDir(node) if *node == folder => "sync folder",
                    Op::SyncDir(node) if *node == top => "sync root",
                    _ => return Ok(()),
                };
                synced.lock().unwrap().push(name.to_string());
                if fail && name == "sync file" {
                    return Err(std::io::Error::other("injected sync failure"));
                }
                Ok(())
            });
            let store = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let removed = Arc::clone(&events);
            let removals = stages::observe(move |at, rel, stage| {
                if at == store.as_path() && stage == Stage::Unlink {
                    removed.lock().unwrap().push(format!("removed {rel}"));
                }
                Ok(())
            });
            ((syncs, removals), events)
        }

        /// What a removal of the clean pair of `sub/a.md` meets, in order:
        /// the syncs of the file, its folder and the root, then the record's
        /// removal and the journal's.
        #[cfg(unix)]
        fn synced_then_removed() -> Vec<String> {
            [
                "sync file",
                "sync folder",
                "sync root",
                "removed v1/documents/sub/a.md.json",
                "removed v1/documents/sub/a.md.journal",
            ]
            .map(str::to_string)
            .to_vec()
        }

        /// An open over a pair that settles clean, its file holding the
        /// head's text, builds nothing, and removes the pair only once the
        /// file, its folder and the workspace's root are synced, the record
        /// before the journal. With another file renamed over the file's name
        /// once the look has it open, the pair stays.
        #[cfg(unix)]
        #[tokio::test]
        async fn an_open_removes_a_pair_that_settled_clean_only_once_its_file_is_synced() {
            for renamed in [false, true] {
                let fx = fixture(&[("sub/a.md", "hello!")]);
                put_clean_pair(&fx);
                let swapped = Arc::new(AtomicBool::new(false));
                let _swap = renamed.then(|| {
                    let (dir, swapped) = (fx.root.path().join("sub"), Arc::clone(&swapped));
                    chan_workspace::look_hooks::before_first_stat(
                        &fx.workspace.root().join("sub/a.md"),
                        move || {
                            std::fs::write(dir.join("a.md.new"), "hello!")?;
                            std::fs::rename(dir.join("a.md.new"), dir.join("a.md"))?;
                            swapped.store(true, Ordering::SeqCst);
                            Ok(())
                        },
                    )
                });
                let (watching, events) = watch_syncs_and_removals(&fx, false);
                let registry = Arc::new(DocRegistry::new());
                load_on_blocking(&registry, &fx.workspace).await;
                drop(watching);
                let events = events.lock().unwrap().clone();
                assert!(
                    registry.get("sub/a.md").is_none(),
                    "renamed: {renamed}: the open builds nothing"
                );
                if !renamed {
                    assert_eq!(events, synced_then_removed());
                    assert_eq!(pair_at(&fx, "sub/a.md"), (false, false));
                    continue;
                }
                assert!(
                    swapped.load(Ordering::SeqCst),
                    "the rename over the name ran"
                );
                assert_eq!(pair_at(&fx, "sub/a.md"), (true, true), "the pair stays");
                assert!(
                    !events.iter().any(|event| event.starts_with("removed")),
                    "{events:?}"
                );
            }
        }

        /// The same in an attach's job, which opens clean from the file: the
        /// file, its folder and the root are synced before the record's
        /// removal is issued. Where the file's sync fails, the attach still
        /// opens clean, its record step owed to the flusher's tick, and the
        /// pair stays.
        #[cfg(unix)]
        #[tokio::test]
        async fn an_attach_removes_a_pair_that_settled_clean_only_once_its_file_is_synced() {
            for fail in [false, true] {
                let fx = fixture(&[("sub/a.md", "hello!")]);
                put_clean_pair(&fx);
                let (watching, events) = watch_syncs_and_removals(&fx, fail);
                let registry = Arc::new(DocRegistry::new());
                let session = loaded(&fx, &registry, "sub/a.md", false).await;
                drop(watching);
                let events = events.lock().unwrap().clone();
                {
                    let st = session.lock_state();
                    assert_eq!(
                        (
                            st.text.as_str(),
                            matches!(st.session_state, SessionState::Clean),
                            st.recovery_pending
                        ),
                        ("hello!", true, true),
                        "fail: {fail}: (text, clean, record step owed)"
                    );
                }
                if fail {
                    assert_eq!(events, vec!["sync file".to_string()]);
                    assert_eq!(pair_at(&fx, "sub/a.md"), (true, true), "the pair stays");
                } else {
                    assert_eq!(events, synced_then_removed());
                    assert_eq!(pair_at(&fx, "sub/a.md"), (false, false));
                }
            }
        }

        /// A clean or removed record beside a journal of its own id, which no
        /// writer leaves there, whether the journal replays, holds content
        /// damage or has its framing damaged after the frames it replays:
        /// the open and an attach each keep a copy of exactly the journal
        /// before they sweep the pair, and build nothing from it.
        #[tokio::test]
        async fn both_loaders_keep_a_settled_records_own_journal_before_they_sweep_the_pair() {
            let record = |state: RecoveryState| {
                record_of(
                    "a.md",
                    "record text",
                    "record text",
                    TEXT_WRITE_LIMIT,
                    state,
                )
            };
            let texts = ["record text!", "record text!!", "record text!!!"];
            for state in [RecoveryState::Clean, RecoveryState::Removed] {
                let replays = journal_of(&record(state.clone()), &texts).0;
                let mut content = journal_of(&record(state.clone()), &texts[..1]).0;
                content.extend(
                    chan_workspace::journal_frames::frame(br#"{"k":"later","version":2}"#).unwrap(),
                );
                let (mut damaged, starts) = journal_of(&record(state.clone()), &texts);
                damaged[starts[1] + 14] ^= 0x01;
                for (kind, bytes) in [
                    ("replays", replays),
                    ("content damage", content),
                    ("damaged after", damaged),
                ] {
                    for open in [true, false] {
                        let label = format!("{state:?}, {kind}, open: {open}");
                        let fx = fixture(&[("a.md", "file text")]);
                        put_pair(&fx, &record(state.clone()), Some(&bytes));
                        let registry = Arc::new(DocRegistry::new());
                        let served = if open {
                            load_on_blocking(&registry, &fx.workspace).await;
                            registry
                                .get("a.md")
                                .map(|session| session.authority_view().0)
                                .ok_or_else(|| "no session".to_string())
                        } else {
                            attached_text(&registry, &fx.workspace, "a.md").await
                        };
                        let expected = if open {
                            Err("no session".to_string())
                        } else {
                            Ok("file text".to_string())
                        };
                        assert_eq!(served, expected, "{label}");
                        assert_eq!(
                            pair_at(&fx, "a.md"),
                            (false, false),
                            "{label}: the pair is swept"
                        );
                        let kept = fx
                            .workspace
                            .paths()
                            .editor_sessions
                            .join("unusable/documents/a.md.journal");
                        assert_eq!(
                            (std::fs::read(kept).ok(), set_aside(&fx)),
                            (Some(bytes.clone()), vec!["a.md.journal".to_string()]),
                            "{label}: a copy of exactly the journal is kept"
                        );
                    }
                }
            }
        }
    }

    // ---- the record slot: what each outcome leaves, and who reads it -----

    mod record_slot {
        use super::pair_load::{
            conflicted, fail_stage, journal_file, journal_of, put_merge_pair, put_pair, record_of,
            set_aside, ID, MERGE_DISK,
        };
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};

        /// What an observer of the store's stages notes, in order.
        type Noted<T> = Arc<Mutex<Vec<T>>>;

        /// A slot as a test compares it: what the store holds, the journal,
        /// the recorded version, and whether a fault is noted, a removal was
        /// issued and a journal's removal is owed.
        pub(super) fn slot_line(
            holds: &str,
            journal: &str,
            at: Option<u64>,
            fault: bool,
            tried: bool,
            journal_owed: bool,
        ) -> String {
            format!(
                "{holds}, journal {journal}, at {at:?}, fault {fault}, tried {tried}, \
                 journal owed {journal_owed}"
            )
        }

        /// What `session`'s slot holds, with `, in flight` where a step's
        /// outcome was never settled.
        pub(super) fn seen(session: &DocSession) -> String {
            let slot = session
                .record_slot
                .try_lock()
                .expect("no record step holds the slot");
            let holds = match &slot.holds {
                Holds::Absent => "absent",
                Holds::Recorded(recorded) if recorded.on_record.class == RecordClass::None => {
                    "class none"
                }
                Holds::Recorded(_) => "recorded",
                Holds::Unsettled => "unsettled",
            };
            let journal = match slot.journal {
                SlotJournal::None { .. } => "none",
                SlotJournal::Own { .. } => "own",
                SlotJournal::Foreign => "foreign",
            };
            let mut line = slot_line(
                holds,
                journal,
                slot.recorded_version,
                slot.fault.is_some(),
                slot.removal_issued,
                slot.journal_owed(),
            );
            if slot.in_flight {
                line.push_str(", in flight");
            }
            line
        }

        /// The record at `path`'s name in `fx`'s store, as its text, its
        /// version and the journal id it names, and whether a journal is at
        /// its name.
        pub(super) fn pair_on_disk(
            fx: &Fixture,
            path: &str,
        ) -> (Option<(String, u64, Option<String>)>, bool) {
            let record = match recovery::read(&fx.workspace, RecoveryKind::Document, path) {
                Ok(recovery::Stored::Record(record)) => Some((
                    record.authority.content,
                    record.authority.version,
                    record.journal,
                )),
                Ok(recovery::Stored::Missing) => None,
                Ok(_) | Err(_) => panic!("the store holds something other than a record or none"),
            };
            (record, journal_file(fx, path).exists())
        }

        /// A session an attach built from a dirty pair of `a.md`, whose file
        /// holds `hello`: the record's `hello` at version 1 and a journal of
        /// one batch that makes `hello!`, version 2. Its slot is recorded at
        /// the head over a foreign journal.
        async fn loaded_over_a_journal(fx: &Fixture) -> (DocAttachHandle, Arc<DocSession>) {
            let record = record_of(
                "a.md",
                "hello",
                "hello",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            let (journal, _) = journal_of(&record, &["hello!"]);
            put_pair(fx, &record, Some(&journal));
            let handle = fx
                .registry
                .attach(&fx.workspace, "a.md", "w1", None)
                .await
                .expect("the pair attaches");
            let session = Arc::clone(handle.session());
            assert_eq!(
                seen(&session),
                slot_line("recorded", "foreign", Some(2), false, false, false),
                "fixture: the load's slot"
            );
            (handle, session)
        }

        /// Note, at each stage the publication of `path`'s record reaches in
        /// `fx`'s store, whether its journal is at its name.
        fn journal_at_publication(
            fx: &Fixture,
            path: &str,
        ) -> (stages::Observing, Noted<(Stage, bool)>) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let record = format!("v1/documents/{path}.json");
            let journal = journal_file(fx, path);
            let noted = Arc::new(Mutex::new(Vec::new()));
            let noting = Arc::clone(&noted);
            let observing = stages::observe(move |at, rel, stage| {
                if at == root.as_path()
                    && rel == record
                    && matches!(stage, Stage::PublishStart | Stage::PublishEnd)
                {
                    noting.lock().unwrap().push((stage, journal.exists()));
                }
                Ok(())
            });
            (observing, noted)
        }

        /// Count every stage any operation of `fx`'s store reaches.
        fn count_stages(fx: &Fixture) -> (stages::Observing, Arc<AtomicUsize>) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let reached = Arc::new(AtomicUsize::new(0));
            let counting = Arc::clone(&reached);
            let observing = stages::observe(move |at, _, _| {
                if at == root.as_path() {
                    counting.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            });
            (observing, reached)
        }

        /// A rebase (the tick's, of a push over a loaded pair) settles the
        /// slot from its outcome: `Done` records the new id at the head, with
        /// no journal, and only then removes the old journal, which is at its
        /// name through the publication; `NotDone` leaves the slot and the
        /// pair as they were and the rebase owed; `Unknown` leaves the slot
        /// unsettled, its version kept, and the old journal at its name.
        #[tokio::test]
        async fn a_rebases_outcome_settles_the_slot_and_the_old_journal_goes_only_once_done() {
            for (outcome, failing) in [
                ("done", None),
                ("not done", Some(Stage::PublishStart)),
                ("unknown", Some(Stage::PublishEnd)),
            ] {
                let fx = fixture(&[("a.md", "hello")]);
                let (_handle, session) = loaded_over_a_journal(&fx).await;
                session.apply_replace("c1", "hello!?").unwrap();
                let (watching, journal_seen) = journal_at_publication(&fx, "a.md");
                let failure = failing.map(|stage| fail_stage(&fx, stage, "v1/documents/a.md.json"));
                session.persist_pending_recovery(&fx.workspace).await;
                drop(watching);
                if let Some((failing, fired)) = failure {
                    drop(failing);
                    assert_eq!(fired.load(Ordering::SeqCst), 1, "{outcome}: the hook fired");
                }
                let journal_seen = journal_seen.lock().unwrap().clone();
                let (record, journal) = pair_on_disk(&fx, "a.md");
                let (text, version, id) = record.expect("a record is at its name");
                let pending = session.lock_state().recovery_pending;
                let new_id = id.as_deref() != Some(ID);
                let expected = match outcome {
                    "done" => (
                        vec![(Stage::PublishStart, true), (Stage::PublishEnd, true)],
                        slot_line("recorded", "none", Some(3), false, false, false),
                        ("hello!?", 3, true),
                        false,
                        false,
                    ),
                    "not done" => (
                        vec![(Stage::PublishStart, true)],
                        slot_line("recorded", "foreign", Some(2), true, false, false),
                        ("hello", 1, false),
                        true,
                        true,
                    ),
                    _ => (
                        vec![(Stage::PublishStart, true), (Stage::PublishEnd, true)],
                        slot_line("unsettled", "foreign", Some(2), true, false, false),
                        ("hello!?", 3, true),
                        true,
                        true,
                    ),
                };
                assert_eq!(
                    (
                        journal_seen,
                        seen(&session),
                        (text.as_str(), version, new_id),
                        journal,
                        pending
                    ),
                    expected,
                    "{outcome}: (the journal at each publication stage, the slot, the record's \
                     (text, version, new id), the journal after, the rebase owed)"
                );
            }
        }

        /// An invalidation (the settlement of a flush that leaves a loaded
        /// pair's session clean, its intent's rebase having voided the
        /// loaded journal) settles the slot from its outcome: `Done` leaves
        /// it absent and the journal's removal follows; `NotDone` leaves the
        /// slot and the pair as the intent's rebase left them, the
        /// invalidation owed; `Unknown` leaves the slot unsettled with no
        /// version. The void journal goes after the step either way.
        #[tokio::test]
        async fn an_invalidations_outcome_settles_the_slot() {
            for (outcome, failing) in [
                ("done", None),
                ("not done", Some((Stage::Unlink, "v1/documents/a.md.json"))),
                ("unknown", Some((Stage::UnlinkDirSync, "v1/documents"))),
            ] {
                let fx = fixture(&[("a.md", "hello")]);
                let (_handle, session) = loaded_over_a_journal(&fx).await;
                let failure = failing.map(|(stage, rel)| fail_stage(&fx, stage, rel));
                let io = session.lock_io().await;
                assert!(
                    flush_session_locked(&session, &fx.workspace, &fx.self_writes, io)
                        .await
                        .0,
                    "{outcome}: fixture: the flush wrote the file"
                );
                if let Some((failing, fired)) = failure {
                    drop(failing);
                    // An unknown removal's sync is met again by the void
                    // journal's removal.
                    let reaches = if outcome == "unknown" { 2 } else { 1 };
                    assert_eq!(
                        fired.load(Ordering::SeqCst),
                        reaches,
                        "{outcome}: the hook fired"
                    );
                }
                let expected = match outcome {
                    "done" => (
                        slot_line("absent", "none", None, false, false, false),
                        (None, false),
                        false,
                    ),
                    "not done" => (
                        slot_line("recorded", "none", Some(2), true, true, false),
                        (Some(("hello!".to_string(), 2, true)), false),
                        true,
                    ),
                    _ => (
                        slot_line("unsettled", "none", None, true, true, false),
                        (None, false),
                        true,
                    ),
                };
                let (record, journal) = pair_on_disk(&fx, "a.md");
                assert_eq!(
                    (
                        seen(&session),
                        (
                            record.map(|(text, version, id)| (
                                text,
                                version,
                                id.is_some_and(|id| id != ID)
                            )),
                            journal
                        ),
                        session.lock_state().recovery_pending
                    ),
                    expected,
                    "{outcome}: (the slot, the pair, the invalidation owed)"
                );
            }
        }

        /// A void journal whose removal fails after a rebase that is `Done`
        /// fails no caller: the slot owes it and notes no fault, since the
        /// removal is cleanup and not a step of the record, and the
        /// flusher's next tick removes it.
        #[tokio::test]
        async fn a_void_journals_removal_that_fails_fails_no_caller_and_the_tick_retries_it() {
            let fx = fixture(&[("a.md", "hello")]);
            let (handle, session) = loaded_over_a_journal(&fx).await;
            handle
                .push(
                    Ok(&fx.workspace),
                    2,
                    None,
                    vec![update("c1", json!([6, [0, "?"]]))],
                )
                .await
                .unwrap();
            let (failing, fired) = fail_stage(&fx, Stage::Unlink, "v1/documents/a.md.journal");
            let stepped = session.persist_record(&fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            assert_eq!(
                (
                    stepped,
                    seen(&session),
                    session.lock_state().recovery_pending,
                    journal_file(&fx, "a.md").exists()
                ),
                (
                    Ok(()),
                    slot_line("recorded", "none", Some(3), false, false, true),
                    true,
                    true
                ),
                "(the step's answer, the slot, the step owed, the journal) after its removal failed"
            );
            session.persist_pending_recovery(&fx.workspace).await;
            assert_eq!(
                (seen(&session), journal_file(&fx, "a.md").exists()),
                (
                    slot_line("recorded", "none", Some(3), false, false, false),
                    false
                ),
                "(the slot, the journal) after the tick"
            );
        }

        /// A record step whose caller is dropped while its I/O runs leaves
        /// the slot in flight and the step owed: the next tick takes the
        /// store as unsettled and repairs it by a rebase, though the slot
        /// last saw a record of the head.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_step_dropped_in_flight_leaves_the_slot_unsettled_for_the_tick_to_repair() {
            let fx = fixture(&[("a.md", "hello")]);
            let (handle, _frames) = attach(&fx, "a.md", "w1", None).await;
            handle
                .push(
                    Ok(&fx.workspace),
                    0,
                    None,
                    vec![update("c1", json!([5, [0, "Y"]]))],
                )
                .await
                .unwrap();
            let session = Arc::clone(handle.session());
            session.persist_record(&fx.workspace).await.unwrap();
            let id_on_disk = |fx: &Fixture| pair_on_disk(fx, "a.md").0.and_then(|(_, _, id)| id);
            let first = id_on_disk(&fx);
            let (gate, entered, release, landed) = store_gate();
            session.test_hold_next_store(gate);
            let compacting = {
                let session = Arc::clone(&session);
                let workspace = Arc::clone(&fx.workspace);
                tokio::spawn(async move { session.persist_record(&workspace).await })
            };
            assert!(
                heard_within(entered).await,
                "fixture: the compaction was held"
            );
            compacting.abort();
            assert!(compacting.await.unwrap_err().is_cancelled());
            let _ = release.send(());
            assert!(heard_within(landed).await, "fixture: the compaction landed");
            let free = tokio::time::timeout(Duration::from_secs(5), async {
                while session.record_slot.try_lock().is_err() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(free.is_ok(), "the job let the slot go");
            let compacted = id_on_disk(&fx);
            let left = (seen(&session), session.lock_state().recovery_pending);
            session.persist_pending_recovery(&fx.workspace).await;
            let repaired = id_on_disk(&fx);
            assert!(
                compacted.is_some() && compacted != first,
                "fixture: the compaction published"
            );
            assert_eq!(
                left,
                (
                    format!(
                        "{}, in flight",
                        slot_line("recorded", "none", Some(1), false, false, false)
                    ),
                    true
                ),
                "(the slot, the step owed) once the dropped step's job ended"
            );
            assert_eq!(
                (seen(&session), repaired != compacted),
                (
                    slot_line("recorded", "none", Some(1), false, false, false),
                    true
                ),
                "(the slot, the tick published a new record) after the tick"
            );
        }

        /// A closed session's record steps, the tick's and any other, reach
        /// no stage of the store: an owed rebase, an unsettled slot and an
        /// owed journal removal included.
        #[tokio::test]
        async fn a_closed_sessions_record_steps_write_and_remove_nothing() {
            let fx = fixture(&[("a.md", "hello")]);
            let (_handle, session) = loaded_over_a_journal(&fx).await;
            session.apply_replace("c1", "hello!?").unwrap();
            session.test_mark_record_pending();
            session.record_slot.try_lock().unwrap().journal = SlotJournal::None { owed: true };
            session.closed.store(true, Ordering::SeqCst);
            let (counting, reached) = count_stages(&fx);
            session.persist_pending_recovery(&fx.workspace).await;
            let stepped = session.persist_record(&fx.workspace).await;
            drop(counting);
            assert_eq!(
                (
                    stepped,
                    reached.load(Ordering::SeqCst),
                    pair_on_disk(&fx, "a.md")
                ),
                (
                    Ok(()),
                    0,
                    (Some(("hello".to_string(), 1, Some(ID.to_string()))), true)
                ),
                "(the step's answer, the store's stages reached, the pair)"
            );
        }

        /// A line of the text of the over-2 MiB document the empty record's
        /// tests keep in a removed session, which no other text holds.
        const KEPT: &str = "a line of the text a removed session keeps for its pages";

        /// The over-2 MiB text of those tests, of [`KEPT`] lines.
        fn kept_text() -> String {
            format!("{KEPT}\n").repeat(2_700_000 / (KEPT.len() + 1))
        }

        /// Whether any file under `dir` holds `needle`.
        fn holds_text(dir: &std::path::Path, needle: &str) -> bool {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    let path = entry.path();
                    if path.is_dir() {
                        holds_text(&path, needle)
                    } else {
                        std::fs::read(&path).is_ok_and(|bytes| {
                            bytes
                                .windows(needle.len())
                                .any(|window| window == needle.as_bytes())
                        })
                    }
                })
            })
        }

        /// Note, at the end of each publication of `a.md`'s record in `fx`'s
        /// store, the record's size and whether any file of the store holds
        /// [`KEPT`].
        fn published_sizes(fx: &Fixture) -> (stages::Observing, Noted<(u64, bool)>) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let noted = Arc::new(Mutex::new(Vec::new()));
            let noting = Arc::clone(&noted);
            let observing = stages::observe(move |at, rel, stage| {
                if at == root.as_path()
                    && rel == "v1/documents/a.md.json"
                    && stage == Stage::PublishEnd
                {
                    let size = std::fs::metadata(root.join(rel)).map_or(0, |meta| meta.len());
                    noting.lock().unwrap().push((size, holds_text(&root, KEPT)));
                }
                Ok(())
            });
            (observing, noted)
        }

        /// A session of `a.md`, a file of over 2 MiB of [`KEPT`] lines, whose
        /// edit was recorded and written and whose invalidation then was
        /// `Unknown`, and whose file is then gone: removed, keeping its text,
        /// its slot unsettled with no version and a removal issued.
        async fn removed_after_an_unknown_invalidation(
            fx: &Fixture,
        ) -> (DocAttachHandle, Arc<DocSession>) {
            let text = kept_text();
            std::fs::write(fx.root.path().join("a.md"), &text).unwrap();
            let (handle, _frames) = attach(fx, "a.md", "w1", None).await;
            let end = text.len() as u64 - 1;
            handle
                .push(
                    Ok(&fx.workspace),
                    0,
                    None,
                    vec![update("c1", json!([end, [1, "!"]]))],
                )
                .await
                .unwrap();
            let session = Arc::clone(handle.session());
            session.persist_record(&fx.workspace).await.unwrap();
            assert!(
                flush_session(&session, &fx.workspace, &fx.self_writes).await,
                "fixture: the flush wrote the file"
            );
            let (failing, fired) = fail_stage(fx, Stage::UnlinkDirSync, "v1/documents");
            let _ = session.persist_record(&fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "fixture: the hook fired");
            std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
            session.mark_removed();
            {
                let st = session.lock_state();
                assert!(
                    matches!(st.session_state, SessionState::Removed) && st.text.len() > 2 << 20,
                    "fixture: removed, keeping its text"
                );
            }
            assert_eq!(
                seen(&session),
                slot_line("unsettled", "none", None, true, true, false),
                "fixture: the slot"
            );
            (handle, session)
        }

        /// A removed session that keeps over 2 MiB of text, whose
        /// invalidation was `Unknown`, is repaired by the empty record: a
        /// few hundred bytes, no text of the session in the store. Its
        /// removal that fails leaves the slot owing it, and the reaper leaves
        /// the session, by the slot itself; the next tick publishes the
        /// empty record again and removes it, the slot is absent, and the
        /// session is reaped after its grace.
        #[tokio::test]
        async fn a_removed_sessions_repair_publishes_the_empty_record_and_removes_it() {
            let fx = fixture(&[]);
            let (handle, session) = removed_after_an_unknown_invalidation(&fx).await;
            drop(handle);
            backdate_detach(&session);
            let (watching, published) = published_sizes(&fx);
            let (failing, fired) = fail_stage(&fx, Stage::Unlink, "v1/documents/a.md.json");
            session.persist_pending_recovery(&fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            let between = seen(&session);
            // The reaper reads the slot, not only the flag the slot sets.
            session.lock_state().recovery_pending = false;
            fx.registry.reap_pass();
            let reaped_between = session.closed.load(Ordering::SeqCst);
            session.lock_state().recovery_pending = true;
            session.persist_pending_recovery(&fx.workspace).await;
            drop(watching);
            let published = published.lock().unwrap().clone();
            let after = (seen(&session), pair_on_disk(&fx, "a.md"));
            fx.registry.reap_pass();
            assert_eq!(
                (between, reaped_between),
                (
                    slot_line("class none", "none", None, true, true, false),
                    false
                ),
                "(the slot, reaped) once the empty record's removal failed"
            );
            assert_eq!(published.len(), 2, "two publications: {published:?}");
            assert!(
                published.iter().all(|&(size, kept)| size < 1024 && !kept),
                "(the record's size, the store holds the session's text) at each publication: \
                 {published:?}"
            );
            assert_eq!(
                (after, session.closed.load(Ordering::SeqCst)),
                (
                    (
                        slot_line("absent", "none", None, false, false, false),
                        (None, false)
                    ),
                    true
                ),
                "((the slot, the pair) after the next tick, reaped after its grace)"
            );
        }

        /// The empty record's publication that is `NotDone` is tried again
        /// at the next tick from the publication, never by a removal alone.
        #[tokio::test]
        async fn an_empty_record_whose_publication_is_not_done_is_published_again_next_tick() {
            let fx = fixture(&[]);
            let (_handle, session) = removed_after_an_unknown_invalidation(&fx).await;
            let (watching, published) = published_sizes(&fx);
            let (failing, fired) = fail_stage(&fx, Stage::PublishStart, "v1/documents/a.md.json");
            session.persist_pending_recovery(&fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            let between = (seen(&session), published.lock().unwrap().len());
            session.persist_pending_recovery(&fx.workspace).await;
            drop(watching);
            assert_eq!(
                between,
                (slot_line("unsettled", "none", None, true, true, false), 0),
                "(the slot, publications) after a publication that is not done"
            );
            assert_eq!(
                (
                    seen(&session),
                    published.lock().unwrap().len(),
                    pair_on_disk(&fx, "a.md")
                ),
                (
                    slot_line("absent", "none", None, false, false, false),
                    1,
                    (None, false)
                ),
                "(the slot, publications, the pair) after the next tick"
            );
        }

        /// Once the empty record is `Done` and its removal is not, text
        /// unwritten again is rebased over it, which ends the owed removal:
        /// a tick after that reaches no stage of the store, and a load over
        /// a copy of the store and the workspace loads that text.
        #[tokio::test]
        async fn text_unwritten_again_over_the_empty_record_is_rebased_and_never_emptied() {
            let fx = fixture(&[]);
            let (_handle, session) = removed_after_an_unknown_invalidation(&fx).await;
            let (failing, fired) = fail_stage(&fx, Stage::Unlink, "v1/documents/a.md.json");
            session.persist_pending_recovery(&fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            assert_eq!(
                seen(&session),
                slot_line("class none", "none", None, true, true, false),
                "fixture: the empty record is published and its removal owed"
            );
            session.apply_replace("$test", "written again").unwrap();
            session.persist_pending_recovery(&fx.workspace).await;
            let version = session.lock_state().version;
            let rebased = (
                seen(&session),
                pair_on_disk(&fx, "a.md").0.map(|(text, ..)| text),
            );
            session.lock_state().recovery_pending = true;
            let (counting, reached) = count_stages(&fx);
            session.persist_pending_recovery(&fx.workspace).await;
            drop(counting);
            assert_eq!(
                (rebased, reached.load(Ordering::SeqCst)),
                (
                    (
                        slot_line("recorded", "none", Some(version), false, false, false),
                        Some("written again".to_string())
                    ),
                    0
                ),
                "((the slot, the record's text) after the rebase, stages a later tick reached)"
            );
            let copy = fixture(&[]);
            super::pair_load::copy_tree(
                &fx.workspace.paths().editor_sessions,
                &copy.workspace.paths().editor_sessions,
            );
            let loaded = Arc::new(DocRegistry::new())
                .attach(&copy.workspace, "a.md", "w1", None)
                .await
                .map(|handle| handle.session().authority_view().0);
            assert_eq!(loaded.ok().as_deref(), Some("written again"));
        }

        /// A load over a copy of the store taken between the empty record's
        /// two steps sweeps the empty record and builds nothing from it.
        #[tokio::test]
        async fn a_load_between_the_empty_records_two_steps_sweeps_it_and_builds_nothing() {
            let fx = fixture(&[]);
            let (_handle, session) = removed_after_an_unknown_invalidation(&fx).await;
            let copy = fixture(&[]);
            let copied = Arc::new(AtomicUsize::new(0));
            let copying = {
                let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
                let (from, to) = (
                    fx.workspace.paths().editor_sessions.clone(),
                    copy.workspace.paths().editor_sessions.clone(),
                );
                let copied = Arc::clone(&copied);
                stages::observe(move |at, rel, stage| {
                    if at == root.as_path()
                        && rel == "v1/documents/a.md.json"
                        && stage == Stage::Unlink
                        && copied.fetch_add(1, Ordering::SeqCst) == 0
                    {
                        super::pair_load::copy_tree(&from, &to);
                    }
                    Ok(())
                })
            };
            session.persist_pending_recovery(&fx.workspace).await;
            drop(copying);
            assert_eq!(copied.load(Ordering::SeqCst), 1, "the copy was taken");
            let copied_record = pair_on_disk(&copy, "a.md")
                .0
                .map(|(text, version, _)| (text, version));
            let registry = Arc::new(DocRegistry::new());
            load_on_blocking(&registry, &copy.workspace).await;
            let attached = registry.attach(&copy.workspace, "a.md", "w1", None).await;
            assert_eq!(
                (
                    copied_record,
                    registry.recovery_notices(),
                    pair_on_disk(&copy, "a.md"),
                    matches!(
                        attached,
                        Err(AttachError::Workspace(ChanError::NotFound(_)))
                    )
                ),
                (Some((String::new(), 0)), Vec::new(), (None, false), true),
                "(the copy's record, what the load told, the copy's pair after it, the attach \
                 not found)"
            );
        }

        /// A rebase forced over its record budget is `NotDone`: the slot
        /// keeps its pair, and the old pair still loads the text it held.
        #[tokio::test]
        async fn a_rebase_over_its_budget_leaves_the_old_pair_that_still_loads() {
            let fx = fixture(&[("a.md", "hello")]);
            let (_handle, session) = loaded_over_a_journal(&fx).await;
            session.apply_replace("c1", "hello!?").unwrap();
            {
                // A baseline far past what a budget of the text's own size
                // lets a record carry.
                let mut st = session.lock_state();
                st.write_budget = st.text.len() as u64;
                st.baseline.content = "\"".repeat(70_000);
                st.baseline.content_hash = content_hash(&st.baseline.content);
            }
            let stepped = session.persist_record(&fx.workspace).await;
            assert!(
                stepped
                    .as_ref()
                    .is_err_and(|error| error.contains("write too large")),
                "{stepped:?}"
            );
            assert_eq!(
                (seen(&session), pair_on_disk(&fx, "a.md")),
                (
                    slot_line("recorded", "foreign", Some(2), true, false, false),
                    (Some(("hello".to_string(), 1, Some(ID.to_string()))), true)
                ),
                "(the slot, the pair) after a rebase over its budget"
            );
            let loaded = Arc::new(DocRegistry::new())
                .attach(&fx.workspace, "a.md", "w2", None)
                .await
                .map(|handle| handle.session().authority_view().0);
            assert_eq!(loaded.ok().as_deref(), Some("hello!"));
        }

        /// A journal of a clean or a removed record's own id, which no
        /// writer leaves there, is preserved by a verified copy before the
        /// load sweeps the pair, and told of; the attach opens from the file.
        #[tokio::test]
        async fn a_journal_of_a_settled_records_id_is_preserved_by_a_copy_before_the_sweep() {
            for state in [RecoveryState::Clean, RecoveryState::Removed] {
                let fx = fixture(&[("a.md", "file text")]);
                let record = record_of(
                    "a.md",
                    "record text",
                    "record text",
                    TEXT_WRITE_LIMIT,
                    state.clone(),
                );
                let (journal, _) = journal_of(&record, &["record text!"]);
                put_pair(&fx, &record, Some(&journal));
                let registry = Arc::new(DocRegistry::new());
                let attached = registry
                    .attach(&fx.workspace, "a.md", "w1", None)
                    .await
                    .map(|handle| handle.session().authority_view().0);
                let copy = fx
                    .workspace
                    .paths()
                    .editor_sessions
                    .join("unusable/documents/a.md.journal");
                assert_eq!(
                    (
                        attached.ok(),
                        set_aside(&fx),
                        std::fs::read(&copy).ok() == Some(journal.clone()),
                        pair_on_disk(&fx, "a.md"),
                        registry.recovery_notices().len()
                    ),
                    (
                        Some("file text".to_string()),
                        vec!["a.md.journal".to_string()],
                        true,
                        (None, false),
                        1
                    ),
                    "{state:?}: (served, set aside, the copy holds the journal, the pair, notices)"
                );
            }
        }

        /// That copy not `Done` refuses the load, and the pair is left.
        #[tokio::test]
        async fn a_settled_records_own_journal_whose_copy_is_not_done_refuses_the_load() {
            let fx = fixture(&[("a.md", "file text")]);
            let record = record_of(
                "a.md",
                "record text",
                "record text",
                TEXT_WRITE_LIMIT,
                RecoveryState::Clean,
            );
            let (journal, _) = journal_of(&record, &["record text!"]);
            put_pair(&fx, &record, Some(&journal));
            let (failing, fired) =
                fail_stage(&fx, Stage::CopyCreate, "unusable/documents/a.md.journal");
            let attached = Arc::new(DocRegistry::new())
                .attach(&fx.workspace, "a.md", "w1", None)
                .await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            assert!(attached.is_err(), "the load went on");
            assert_eq!(
                pair_on_disk(&fx, "a.md"),
                (
                    Some(("record text".to_string(), 1, Some(ID.to_string()))),
                    true
                )
            );
        }

        /// A load hands each session the slot's first state: absent for one
        /// built from its file; recorded at the pair's version over no
        /// journal for a pair with none, and for a merge whose record the
        /// load wrote; and, for an attach that swept a clean record whose
        /// removal was not `Done`, recorded at class none (`NotDone`) or
        /// unsettled (`Unknown`), a later invalidation's removal issued.
        /// Every slot over a record with no journal of its id beside it owes
        /// the removal of whatever is at the journal's name.
        #[tokio::test]
        async fn a_load_hands_each_session_its_slots_first_state() {
            let first_state = |label: &'static str| async move {
                let fx = fixture(&[(
                    "a.md",
                    if label == "merge" {
                        MERGE_DISK
                    } else {
                        "hello"
                    },
                )]);
                let mut failing = None;
                match label {
                    "file" => {}
                    "record alone" => {
                        let record = record_of(
                            "a.md",
                            "helloY",
                            "hello",
                            TEXT_WRITE_LIMIT,
                            RecoveryState::Dirty,
                        );
                        put_pair(&fx, &record, None);
                    }
                    "merge" => {
                        put_merge_pair(&fx, "a.md");
                    }
                    _ => {
                        let record =
                            record_of("a.md", "x", "x", TEXT_WRITE_LIMIT, RecoveryState::Clean);
                        put_pair(&fx, &record, None);
                        failing = Some(if label == "sweep not done" {
                            fail_stage(&fx, Stage::Unlink, "v1/documents/a.md.json")
                        } else {
                            fail_stage(&fx, Stage::UnlinkDirSync, "v1/documents")
                        });
                    }
                }
                let registry = Arc::new(DocRegistry::new());
                let handle = registry
                    .attach(&fx.workspace, "a.md", "w1", None)
                    .await
                    .expect("the attach builds a session");
                if let Some((failing, fired)) = failing {
                    drop(failing);
                    assert_eq!(fired.load(Ordering::SeqCst), 1, "{label}: the hook fired");
                }
                let owed = handle.session().lock_state().recovery_pending;
                (seen(handle.session()), owed)
            };
            let cases = [
                (
                    "file",
                    slot_line("absent", "none", None, false, false, false),
                    false,
                ),
                (
                    "record alone",
                    slot_line("recorded", "none", Some(1), false, false, true),
                    true,
                ),
                (
                    "merge",
                    slot_line("recorded", "none", Some(3), false, false, true),
                    true,
                ),
                (
                    "sweep not done",
                    slot_line("class none", "none", None, true, true, true),
                    true,
                ),
                (
                    "sweep unknown",
                    slot_line("unsettled", "none", None, true, true, true),
                    true,
                ),
            ];
            for (label, slot, owed) in cases {
                assert_eq!(
                    first_state(label).await,
                    (slot, owed),
                    "{label}: (the slot, a step owed)"
                );
            }
        }

        /// A clean stop, a close for good of a session whose text its flush
        /// writes and of one in a conflict, each loaded over a journal and
        /// then pushed to until it holds a journal of its own, leaves no
        /// journal in the store.
        #[tokio::test]
        async fn a_clean_stop_leaves_no_journal_in_the_store() {
            let fx = fixture(&[("a.md", "hello"), ("b.md", "one disk\n")]);
            let written = record_of(
                "a.md",
                "hello",
                "hello",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            let (journal, _) = journal_of(&written, &["hello!"]);
            put_pair(&fx, &written, Some(&journal));
            let held = record_of(
                "b.md",
                "one local\n",
                "one\n",
                TEXT_WRITE_LIMIT,
                conflicted("one\n", "one disk\n", 1),
            );
            let (journal, _) = journal_of(&held, &["one local!\n"]);
            put_pair(&fx, &held, Some(&journal));
            let (a, _a_frames) = attach(&fx, "a.md", "w1", None).await;
            let (b, _b_frames) = attach(&fx, "b.md", "w1", None).await;
            assert_eq!(
                (
                    journal_file(&fx, "a.md").exists(),
                    journal_file(&fx, "b.md").exists()
                ),
                (true, true),
                "fixture: each session loaded over its journal"
            );
            // The first push takes the record step over the loaded journal,
            // the second creates the session's own journal, the third
            // appends to it.
            for handle in [&a, &b] {
                for text in ["X", "Y", "Z"] {
                    let (base, end) = {
                        let st = handle.session().lock_state();
                        (st.version, st.len16)
                    };
                    let pushed = handle
                        .push(
                            Ok(&fx.workspace),
                            base,
                            None,
                            vec![update("c1", json!([end, [0, text]]))],
                        )
                        .await;
                    assert!(pushed.is_ok(), "fixture: the push lands: {pushed:?}");
                }
            }
            let own = |handle: &DocAttachHandle| seen(handle.session()).contains("journal own");
            assert_eq!(
                (
                    own(&a),
                    own(&b),
                    journal_file(&fx, "a.md").exists(),
                    journal_file(&fx, "b.md").exists()
                ),
                (true, true, true, true),
                "fixture: each session holds a journal of its own"
            );
            let closed = fx
                .registry
                .close_all_at_shutdown(Some(&fx.workspace), &fx.self_writes, StopKind::Close)
                .await;
            let journals: Vec<String> =
                std::fs::read_dir(fx.workspace.paths().editor_sessions.join("v1/documents"))
                    .map(|entries| {
                        entries
                            .flatten()
                            .map(|entry| entry.file_name().to_string_lossy().into_owned())
                            .filter(|name| name.ends_with(".journal"))
                            .collect()
                    })
                    .unwrap_or_default();
            assert_eq!(
                (closed.lost, closed.unwritten, journals),
                (
                    Vec::<String>::new(),
                    vec!["b.md".to_string()],
                    Vec::<String>::new()
                ),
                "(lost, closed unwritten, journals left in the store)"
            );
        }

        /// Whether `session`'s pair is current, and whether a close would
        /// judge its text unrecorded, read as the slot's predicates read
        /// them: the slot held, then the state lock.
        fn judged(session: &DocSession) -> (bool, bool) {
            let slot = session
                .record_slot
                .try_lock()
                .expect("no record step holds the slot");
            let st = session.lock_state();
            (slot.current(&st), slot.unrecorded(&st))
        }

        /// A record an older release wrote names no journal id, so no
        /// journal can extend it: the session an attach loads from it is
        /// recorded at the head, and a close counts its text as recorded,
        /// but its pair is not current. The flusher's tick rebases it once,
        /// the same text at the same version under a new id; the pair is
        /// then current, and a further tick touches nothing in the store.
        #[tokio::test]
        async fn a_record_that_names_no_journal_is_rebased_once_under_a_new_id() {
            let fx = fixture(&[("a.md", "hello")]);
            let mut record = record_of(
                "a.md",
                "helloY",
                "hello",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            record.journal = None;
            put_pair(&fx, &record, None);
            let handle = fx
                .registry
                .attach(&fx.workspace, "a.md", "w1", None)
                .await
                .expect("the record attaches");
            let session = Arc::clone(handle.session());
            let (current_at_load, unrecorded_at_load) = judged(&session);
            assert_eq!(
                (
                    seen(&session),
                    unrecorded_at_load,
                    session.lock_state().recovery_pending
                ),
                (
                    slot_line("recorded", "none", Some(1), false, false, true),
                    false,
                    true
                ),
                "(the slot, a close counts the text unrecorded, a step owed) after the load"
            );
            session.persist_pending_recovery(&fx.workspace).await;
            let (record, journal) = pair_on_disk(&fx, "a.md");
            let (text, version, id) = record.expect("a record is at its name");
            assert_eq!(
                (text.as_str(), version, id.is_some(), journal),
                ("helloY", 1, true, false),
                "the record names an id after the tick: (text, version, names an id, a journal)"
            );
            assert_eq!(
                (current_at_load, judged(&session), seen(&session)),
                (
                    false,
                    (true, false),
                    slot_line("recorded", "none", Some(1), false, false, false)
                ),
                "(current at the load, (current, unrecorded) after the tick, the slot)"
            );
            session.lock_state().recovery_pending = true;
            let (counting, reached) = count_stages(&fx);
            session.persist_pending_recovery(&fx.workspace).await;
            drop(counting);
            assert_eq!(
                (reached.load(Ordering::SeqCst), pair_on_disk(&fx, "a.md").0),
                (0, Some((text, version, id))),
                "(the stages a further tick reached, the record after it)"
            );
        }

        /// An open that keeps a gone file's text as a draft, whose removal
        /// of the record once the draft is proven answers `Unknown`, may
        /// have removed the record: the session it builds in conflict starts
        /// with its slot unsettled, no version and a removal issued, and is
        /// unrecorded until the flusher's tick rebases its text, at its
        /// version, under a new id.
        #[tokio::test]
        async fn an_open_whose_draft_is_not_finished_starts_unsettled_until_the_tick_rebases() {
            let fx = fixture(&[("a.md", "hello")]);
            let record = record_of(
                "a.md",
                "helloY",
                "hello",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            put_pair(&fx, &record, None);
            std::fs::remove_file(fx.root.path().join("a.md")).unwrap();
            let (failing, fired) = fail_stage(&fx, Stage::UnlinkDirSync, "v1/documents");
            load_on_blocking(&fx.registry, &fx.workspace).await;
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            let session = fx
                .registry
                .get("a.md")
                .expect("the open builds the session");
            assert_eq!(
                (
                    seen(&session),
                    judged(&session).1,
                    session.lock_state().recovery_pending
                ),
                (
                    slot_line("unsettled", "none", None, false, true, true),
                    true,
                    true
                ),
                "(the slot, unrecorded, a step owed) after the open"
            );
            let in_conflict = matches!(
                session.lock_state().session_state,
                SessionState::Conflicted(_)
            );
            assert!(in_conflict, "the session holds the text in conflict");
            session.persist_pending_recovery(&fx.workspace).await;
            let (record, journal) = pair_on_disk(&fx, "a.md");
            let (text, version, id) = record.expect("a record is at its name");
            assert_eq!(
                (
                    (
                        text.as_str(),
                        version,
                        id.is_some_and(|id| id != ID),
                        journal
                    ),
                    seen(&session),
                    judged(&session).1
                ),
                (
                    ("helloY", 1, true, false),
                    slot_line("recorded", "none", Some(1), false, false, false),
                    false
                ),
                "((the record's text, version, a new id, a journal), the slot, unrecorded) \
                 after the tick"
            );
        }

        /// A load whose removal of a void journal beside a usable record
        /// fails still builds the session, and its slot owes that removal:
        /// the journal is at its name after the load, the flusher's first
        /// tick removes it, and the record stays as it was.
        #[tokio::test]
        async fn a_void_journal_the_load_could_not_remove_goes_at_the_first_tick() {
            let fx = fixture(&[("a.md", "hello")]);
            let record = record_of(
                "a.md",
                "helloY",
                "hello",
                TEXT_WRITE_LIMIT,
                RecoveryState::Dirty,
            );
            let void = journal::start(&journal::new_id(), 1).unwrap();
            put_pair(&fx, &record, Some(&void));
            let (failing, fired) = fail_stage(&fx, Stage::Unlink, "v1/documents/a.md.journal");
            let handle = fx
                .registry
                .attach(&fx.workspace, "a.md", "w1", None)
                .await
                .expect("the pair attaches");
            drop(failing);
            assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired");
            let session = Arc::clone(handle.session());
            let the_record = Some(("helloY".to_string(), 1, Some(ID.to_string())));
            assert_eq!(
                pair_on_disk(&fx, "a.md"),
                (the_record.clone(), true),
                "(the record, the journal) after the load"
            );
            let at_load = seen(&session);
            session.persist_pending_recovery(&fx.workspace).await;
            assert_eq!(
                pair_on_disk(&fx, "a.md"),
                (the_record, false),
                "the journal is gone after one tick: (the record, the journal)"
            );
            assert_eq!(
                (at_load, seen(&session)),
                (
                    slot_line("recorded", "none", Some(1), false, false, true),
                    slot_line("recorded", "none", Some(1), false, false, false)
                ),
                "(the slot at the load, after the tick)"
            );
        }
    }

    // ---- a push's step refused after its I/O began is never loaded --------

    mod void_mark {
        use super::pair_load::{copy_tree, fail_stage, journal_file, StageHold};
        use super::record_slot::{pair_on_disk, seen, slot_line};
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};

        const RECORD: &str = "v1/documents/a.md.json";
        const JOURNAL: &str = "v1/documents/a.md.journal";

        /// What `handle`'s push of `text` at the end of its session's text,
        /// at `base`, answers, as its Debug form.
        async fn append(handle: &DocAttachHandle, fx: &Fixture, base: u64, text: &str) -> String {
            let end = handle
                .session()
                .http_read_view()
                .content
                .encode_utf16()
                .count();
            let pushed = handle
                .push(
                    Ok(&fx.workspace),
                    base,
                    None,
                    vec![update("c1", json!([end, [0, text]]))],
                )
                .await;
            format!("{:?}", pushed.map(|_| ()))
        }

        /// Whether `a.md` is marked in `fx`'s store.
        fn marked(fx: &Fixture) -> bool {
            recovery::marked(&fx.workspace, "a.md")
        }

        /// Whether `a.md` was marked in `fx`'s store where the next push of
        /// `session` lets go of its slot, read there by the push's release
        /// hook.
        fn marked_at_release(
            fx: &Fixture,
            session: &DocSession,
        ) -> std::sync::mpsc::Receiver<bool> {
            let (tx, rx) = std::sync::mpsc::channel();
            let workspace = Arc::clone(&fx.workspace);
            session.test_on_next_push_release(move |path| {
                let _ = tx.send(recovery::marked(&workspace, path));
            });
            rx
        }

        /// What the release hook of [`marked_at_release`] read, within the
        /// test's bound.
        fn read_at_release(
            rx: &std::sync::mpsc::Receiver<bool>,
        ) -> Result<bool, std::sync::mpsc::RecvTimeoutError> {
            tokio::task::block_in_place(|| rx.recv_timeout(GATE_BOUND))
        }

        /// What `session`'s slot holds once the guard a job let go of is
        /// released.
        async fn seen_once_free(session: &DocSession) -> String {
            drop(session.record_slot.lock().await);
            seen(session)
        }

        /// A test's ends of a gate at a push's commit: the push says it is
        /// there, then waits for its release.
        fn commit_gate(
            session: &DocSession,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (entered, at_gate) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            session.test_hold_next_push_commit(RecordGate {
                entered,
                release: released,
            });
            (at_gate, release)
        }

        /// A session of `a.md` (`hello`) whose push of `X` is refused after
        /// its record step's rename, the outcome not known: the store holds
        /// `helloX` and the session `hello`.
        async fn a_record_step_not_known(
            fx: &Arc<Fixture>,
        ) -> (
            DocAttachHandle,
            mpsc::UnboundedReceiver<String>,
            Arc<DocSession>,
        ) {
            let (handle, rx) = attach(fx, "a.md", "w1", None).await;
            let session = Arc::clone(handle.session());
            let (failing, failed) = fail_stage(fx, Stage::PublishEnd, RECORD);
            let refused = append(&handle, fx, 0, "X").await;
            drop(failing);
            assert_eq!(
                (
                    refused.as_str(),
                    failed.load(Ordering::SeqCst),
                    session.http_read_view().content.as_str(),
                    pair_on_disk(fx, "a.md").0.map(|(text, ..)| text)
                ),
                ("Err(NotRecorded)", 1, "hello", Some("helloX".to_string())),
                "fixture: (the push's answer, its failures, the text, the record)"
            );
            (handle, rx, session)
        }

        /// Close `fx`'s sessions for good, each record step of the close
        /// failing at `stage` named `rel`, and answer how many failed and
        /// which sessions' text the close lost.
        async fn close_for_good_failing(
            fx: &Fixture,
            stage: Stage,
            rel: &'static str,
        ) -> (usize, Vec<String>) {
            let (failing, failed) = fail_stage(fx, stage, rel);
            let closed = fx
                .registry
                .close_all_at_shutdown(Some(&fx.workspace), &fx.self_writes, StopKind::Close)
                .await;
            drop(failing);
            (failed.load(Ordering::SeqCst), closed.lost)
        }

        /// What a first attach of `a.md` through `registry` serves, or why it
        /// was refused.
        fn attach_doc(
            registry: &Arc<DocRegistry>,
            workspace: &Arc<Workspace>,
        ) -> tokio::task::JoinHandle<Result<Value, String>> {
            let (registry, workspace) = (Arc::clone(registry), Arc::clone(workspace));
            tokio::spawn(async move {
                let mut handle = registry
                    .attach(&workspace, "a.md", "w-later", None)
                    .await
                    .map_err(|error| error.to_string())?;
                let answer = drain(&mut handle.take_frames()).remove(0);
                Ok(answer["doc"].clone())
            })
        }

        /// What a later session serves for `a.md` or why its attach was
        /// refused, then the drafts, the pair and whether the path is marked.
        type Later = (
            Result<Value, String>,
            Vec<(String, String)>,
            (Option<(String, u64, Option<String>)>, bool),
            bool,
        );

        /// What a new registry of this process serves for `a.md` in `fx`,
        /// then the drafts, the pair and whether the path is marked.
        async fn served_by_a_later_session(fx: &Fixture) -> Later {
            let later = Arc::new(DocRegistry::new());
            let served = tokio::time::timeout(GATE_BOUND, attach_doc(&later, &fx.workspace))
                .await
                .expect("the attach ends")
                .unwrap();
            (served, drafts(fx), pair_on_disk(fx, "a.md"), marked(fx))
        }

        /// What [`served_by_a_later_session`] answers where the refused
        /// `helloX` is kept as a draft and the file's `hello` served.
        fn kept_as_a_draft() -> Later {
            (
                Ok(json!("hello")),
                vec![("recovered-a.md".to_string(), "helloX".to_string())],
                (None, false),
                false,
            )
        }

        /// A copy of `fx` as a crash leaves it at this instant, its drafts
        /// included.
        fn copy_with_drafts(fx: &Fixture) -> Fixture {
            let copy = crashed_copy(fx);
            if fx.workspace.drafts_dir().is_dir() {
                copy_tree(fx.workspace.drafts_dir(), copy.workspace.drafts_dir());
            }
            copy
        }

        /// The text of each draft of `fx`, by name.
        fn drafts(fx: &Fixture) -> Vec<(String, String)> {
            let Ok(names) = std::fs::read_dir(fx.workspace.drafts_dir()) else {
                return Vec::new();
            };
            let mut drafts: Vec<(String, String)> = names
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter_map(|name| {
                    let primary = fx.workspace.drafts_dir().join(&name).join("draft.md");
                    std::fs::read_to_string(primary)
                        .ok()
                        .map(|text| (name, text))
                })
                .collect();
            drafts.sort();
            drafts
        }

        /// What a load over `copy` serves for `a.md`, and the drafts it holds.
        async fn what_a_copy_keeps(copy: &Fixture) -> (Value, Vec<(String, String)>) {
            (served(copy, "a.md").await.1, drafts(copy))
        }

        /// A record step held past its push's deadline lands once the push
        /// is answered `not-recorded`, and the session's repair fails at its
        /// close for good. A new registry of the same process then attaches:
        /// the refused edit is not served, its text is kept as a draft, the
        /// pair is removed and the mark cleared, and a copy taken after the
        /// draft, and one taken after the record's removal, each keep the
        /// refused text.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_step_refused_after_its_io_began_is_not_served_by_a_later_session() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let at_release = marked_at_release(&fx, &session);
            fx.registry
                .test_set_push_deadline(Duration::from_millis(300));
            let held = StageHold::new(&fx, Stage::PublishStart, RECORD, RECORD);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { append(&ha, &fx, 0, "X").await })
            };
            let entered = held.entered();
            let refused = tokio::time::timeout(GATE_BOUND, pushing)
                .await
                .expect("the push is answered by its deadline")
                .unwrap();
            held.release();
            let released = read_at_release(&at_release);
            let (failed, lost) = close_for_good_failing(&fx, Stage::Unlink, RECORD).await;
            let before = (
                entered,
                refused,
                released,
                failed,
                lost,
                session.closed.load(Ordering::SeqCst),
                marked(&fx),
            );

            let later = Arc::new(DocRegistry::new());
            let at_draft = StageHold::new(&fx, Stage::Unlink, RECORD, RECORD);
            let attaching = attach_doc(&later, &fx.workspace);
            let drafted = at_draft.entered();
            let kept_at_draft = copy_with_drafts(&fx);
            let at_removal =
                StageHold::new(&fx, Stage::UnlinkDirSync, "v1/documents", "v1/documents");
            at_draft.release();
            let removed = at_removal.entered();
            let kept_at_removal = copy_with_drafts(&fx);
            at_removal.release();
            let served = tokio::time::timeout(GATE_BOUND, attaching)
                .await
                .expect("the attach ends")
                .unwrap();
            assert_eq!(
                (
                    before,
                    (drafted, removed),
                    (served, drafts(&fx), pair_on_disk(&fx, "a.md"), marked(&fx)),
                    what_a_copy_keeps(&kept_at_draft).await,
                    what_a_copy_keeps(&kept_at_removal).await,
                ),
                (
                    (
                        true,
                        "Err(NotRecorded)".to_string(),
                        Ok(true),
                        1,
                        vec![],
                        true,
                        true
                    ),
                    (true, true),
                    kept_as_a_draft(),
                    (
                        json!("helloX"),
                        vec![("recovered-a.md".to_string(), "helloX".to_string())]
                    ),
                    (
                        json!("hello"),
                        vec![("recovered-a.md".to_string(), "helloX".to_string())]
                    ),
                ),
                "((the push's step held, its answer, marked at its slot's release, the close's \
                 failed repairs, its losses, closed, marked), (the attach's job reached the \
                 record's removal after the draft, then that removal's sync), (what the attach \
                 serves, the drafts, the pair, marked); what a copy taken at the draft and one \
                 taken after the record's removal serve and keep)"
            );
        }

        /// An Everything reset's load (`GoneFiles::Leave`) does not load a
        /// marked path: no session, no draft, the pair and the mark stay,
        /// and the reset's look at the store names the path. The open's load
        /// (`GoneFiles::Draft`) then keeps the refused text as a draft and
        /// tells of it, removes the pair and clears the mark.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_everything_resets_load_leaves_a_marked_path_and_the_opens_load_drafts_it() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (_ha, _rxa, _session) = a_record_step_not_known(&fx).await;
            close_for_good_failing(&fx, Stage::Unlink, RECORD).await;
            let later = Arc::new(DocRegistry::new());
            later
                .load_recoveries_with(&fx.workspace, GoneFiles::Leave)
                .await;
            let at_reset = (
                later.get("a.md").is_some(),
                drafts(&fx),
                pair_on_disk(&fx, "a.md").0.map(|(text, ..)| text),
                marked(&fx),
                recovery::unsettled(&fx.workspace, RecoveryKind::Document).paths,
            );
            later
                .load_recoveries_with(&fx.workspace, GoneFiles::Draft)
                .await;
            let notices = later.recovery_notices();
            assert_eq!(
                (
                    at_reset,
                    (
                        later.get("a.md").is_some(),
                        drafts(&fx),
                        pair_on_disk(&fx, "a.md"),
                        marked(&fx)
                    ),
                    matches!(
                        notices.as_slice(),
                        [RecoveryNotice::Draft { path, draft, .. }]
                            if path == "a.md" && draft == "recovered-a.md"
                    ),
                ),
                (
                    (
                        false,
                        vec![],
                        Some("helloX".to_string()),
                        true,
                        vec!["a.md".to_string()]
                    ),
                    (
                        false,
                        vec![("recovered-a.md".to_string(), "helloX".to_string())],
                        (None, false),
                        false
                    ),
                    true
                ),
                "((after the reset's load: a session, the drafts, the record, marked, what \
                 the reset's look names), (after the open's load: a session, the drafts, the \
                 pair, marked), the draft told of: {notices:?})"
            );
        }

        /// A marked path's load whose attach is cancelled after its draft,
        /// before the pair's removal: a second attach does not pass the
        /// path's lock while the job runs, and once it ends the pair is gone,
        /// the mark cleared, one draft made and told of, and the file served.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_marked_paths_load_whose_attach_is_cancelled_ends_with_its_draft_told() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (_ha, _rxa, _session) = a_record_step_not_known(&fx).await;
            close_for_good_failing(&fx, Stage::Unlink, RECORD).await;
            let later = Arc::new(DocRegistry::new());
            let hold = StageHold::new(&fx, Stage::Unlink, RECORD, RECORD);
            let first = attach_doc(&later, &fx.workspace);
            let entered = hold.entered();
            first.abort();
            let cancelled = first.await.unwrap_err().is_cancelled();
            let second = attach_doc(&later, &fx.workspace);
            tokio::time::sleep(Duration::from_millis(300)).await;
            let waited = !second.is_finished();
            hold.release();
            let served = tokio::time::timeout(GATE_BOUND, second)
                .await
                .expect("the second attach ends")
                .unwrap();
            let notices = later.recovery_notices();
            assert_eq!(
                (
                    (entered, cancelled, waited),
                    (served, drafts(&fx), pair_on_disk(&fx, "a.md"), marked(&fx)),
                    matches!(
                        notices.as_slice(),
                        [RecoveryNotice::Draft { path, draft, .. }]
                            if path == "a.md" && draft == "recovered-a.md"
                    ),
                ),
                ((true, true, true), kept_as_a_draft(), true),
                "((the first load's job reached the record's removal after its draft, its \
                 attach cancelled, the second attach waited), (what the second serves, the \
                 drafts, the pair, marked), the draft told of: {notices:?})"
            );
        }

        /// A push whose task is aborted while its job writes: the job lands
        /// and lets the guard go with the mark armed, which marks the path
        /// before the slot is released. Once the clean session is closed for
        /// good, its repair failing, a new registry of the same process does
        /// not serve the step.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_push_aborted_while_its_step_writes_marks_its_path_before_the_slot_goes() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let at_release = marked_at_release(&fx, &session);
            let held = StageHold::new(&fx, Stage::PublishStart, RECORD, RECORD);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { append(&ha, &fx, 0, "X").await })
            };
            let entered = held.entered();
            pushing.abort();
            let cancelled = pushing.await.unwrap_err().is_cancelled();
            held.release();
            let released = read_at_release(&at_release);
            let in_flight = seen_once_free(&session).await;
            let (failed, lost) = close_for_good_failing(&fx, Stage::Unlink, RECORD).await;
            assert_eq!(
                (
                    (entered, cancelled, released, in_flight, failed, lost),
                    served_by_a_later_session(&fx).await
                ),
                (
                    (
                        true,
                        true,
                        Ok(true),
                        slot_line("absent", "none", None, false, false, false) + ", in flight",
                        1,
                        vec![]
                    ),
                    kept_as_a_draft()
                ),
                "((the step held, the push cancelled, marked at the slot's release, the \
                 slot, the close's failed repairs, its losses), what a later session serves, \
                 the drafts, the pair, marked)"
            );
        }

        /// A push whose task is aborted after its step was `Done` and before
        /// its commit: the guard goes with the mark armed, which marks the
        /// path before the slot is released, and once the clean session is
        /// closed for good, its repair failing, a new registry of the same
        /// process does not serve the step.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_push_aborted_between_its_done_and_its_commit_is_not_served_later() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let at_release = marked_at_release(&fx, &session);
            let (at_gate, _release) = commit_gate(&session);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { append(&ha, &fx, 0, "X").await })
            };
            let entered = tokio::time::timeout(GATE_BOUND, at_gate).await.is_ok();
            pushing.abort();
            let cancelled = pushing.await.unwrap_err().is_cancelled();
            let released = read_at_release(&at_release);
            let text = session.http_read_view().content;
            let (failed, lost) = close_for_good_failing(&fx, Stage::Unlink, RECORD).await;
            assert_eq!(
                (
                    (entered, cancelled, released, text, failed, lost),
                    served_by_a_later_session(&fx).await
                ),
                (
                    (true, true, Ok(true), "hello".to_string(), 1, vec![]),
                    kept_as_a_draft()
                ),
                "((the push at its commit, cancelled, marked at the slot's release, the \
                 text, the close's failed repairs, its losses), what a later session serves, \
                 the drafts, the pair, marked)"
            );
        }

        /// A journal's creation whose outcome is not known, followed by a
        /// record step that is `NotDone`: the push is refused, the slot is
        /// unsettled and owes the journal's removal, and the path is marked.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_record_step_not_done_after_a_creation_not_known_marks_the_path() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                append(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            let at_release = marked_at_release(&fx, &session);
            let (creating, created) = fail_stage(&fx, Stage::FileSync, JOURNAL);
            let (recording, recorded) = fail_stage(&fx, Stage::PublishStart, RECORD);
            let refused = append(&ha, &fx, 1, "Y").await;
            drop((creating, recording));
            assert_eq!(
                (
                    refused,
                    created.load(Ordering::SeqCst),
                    recorded.load(Ordering::SeqCst),
                    session.http_read_view().content,
                    seen(&session),
                    read_at_release(&at_release),
                    marked(&fx)
                ),
                (
                    "Err(NotRecorded)".to_string(),
                    1,
                    1,
                    "helloX".to_string(),
                    slot_line("unsettled", "none", None, true, false, true) + ", in flight",
                    Ok(true),
                    true
                ),
                "(the answer, the creation's and the record's failures, the text, the slot, \
                 marked at the slot's release, marked)"
            );
        }

        /// A push whose step is `Done` but held at its commit past its
        /// deadline is refused and not committed: the slot is unsettled and
        /// the path marked.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_done_held_past_the_deadline_before_its_commit_marks_the_path() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            fx.registry
                .test_set_push_deadline(Duration::from_millis(300));
            let (at_gate, release) = commit_gate(&session);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { append(&ha, &fx, 0, "X").await })
            };
            let entered = tokio::time::timeout(GATE_BOUND, at_gate).await.is_ok();
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = release.send(());
            let refused = tokio::time::timeout(GATE_BOUND, pushing)
                .await
                .expect("the push ends")
                .unwrap();
            assert_eq!(
                (
                    entered,
                    refused,
                    session.http_read_view().content,
                    seen(&session),
                    marked(&fx)
                ),
                (
                    true,
                    "Err(NotRecorded)".to_string(),
                    "hello".to_string(),
                    slot_line("unsettled", "none", None, false, false, false) + ", in flight",
                    true
                ),
                "(the push at its commit, its answer, the text, the slot, marked)"
            );
        }

        /// A marked path whose repairs end in the empty record, its
        /// publication not known with the rename done, stays marked; once
        /// its clean session is closed for good, a new registry of the same
        /// process sweeps that record with no draft, clears the mark and
        /// serves the file.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_marked_path_whose_record_holds_nothing_unwritten_is_swept_with_no_draft() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (_ha, _rxa, session) = a_record_step_not_known(&fx).await;
            let (failing, removal) = fail_stage(&fx, Stage::Unlink, RECORD);
            session.persist_pending_recovery(&fx.workspace).await;
            drop(failing);
            let after_removal = (removal.load(Ordering::SeqCst), marked(&fx));
            let (failed, lost) = close_for_good_failing(&fx, Stage::PublishEnd, RECORD).await;
            let empty = recovery::read(&fx.workspace, RecoveryKind::Document, "a.md");
            let empty = matches!(
                empty,
                Ok(recovery::Stored::Record(record))
                    if matches!(record.lifecycle, RecoveryState::Clean)
                        && record.authority.content.is_empty()
            );
            assert_eq!(
                (
                    after_removal,
                    (failed, lost, empty, marked(&fx)),
                    served_by_a_later_session(&fx).await
                ),
                (
                    (1, true),
                    (1, vec![], true, true),
                    (Ok(json!("hello")), vec![], (None, false), false)
                ),
                "((the tick's failed removal, marked), (the close's failed publications, its \
                 losses, the empty record at the name, marked), what a later session serves, \
                 the drafts, the pair, marked)"
            );
        }

        /// A push whose task is aborted while its job creates the journal:
        /// the creation lands after the push abandoned it, so the file is at
        /// the journal's name with its handle closed and nothing of the slot
        /// covering it. The tick's repair takes the step left in flight as
        /// owing that file's removal, and removes it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_journal_a_push_left_with_nobody_to_take_it_is_removed_by_the_repair() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                append(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            let at_release = marked_at_release(&fx, &session);
            let held = StageHold::new(&fx, Stage::FileSync, JOURNAL, JOURNAL);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { append(&ha, &fx, 1, "Y").await })
            };
            let entered = held.entered();
            pushing.abort();
            let cancelled = pushing.await.unwrap_err().is_cancelled();
            held.release();
            let released = read_at_release(&at_release);
            let left = (
                journal_file(&fx, "a.md").exists(),
                seen_once_free(&session).await,
                session.lock_state().recovery_pending,
            );
            session.persist_pending_recovery(&fx.workspace).await;
            assert_eq!(
                (
                    (entered, cancelled, released, left),
                    pair_on_disk(&fx, "a.md")
                        .0
                        .map(|(text, version, _)| (text, version)),
                    journal_file(&fx, "a.md").exists(),
                    seen(&session),
                    marked(&fx)
                ),
                (
                    (
                        true,
                        true,
                        Ok(true),
                        (
                            true,
                            slot_line("recorded", "none", None, false, false, false)
                                + ", in flight",
                            true
                        )
                    ),
                    Some(("helloX".to_string(), 1)),
                    false,
                    slot_line("recorded", "none", Some(1), false, false, false),
                    false
                ),
                "((the creation held, the push cancelled, marked at the slot's release, (the \
                 journal's file, the slot, the record due) once the job ended), the record \
                 after the tick, the journal's file, the slot, marked)"
            );
        }

        /// A hold on the first removal of `rel` in `fx`'s store that is not a
        /// creation's removal of what it found at its name: that removal says
        /// it is there, then waits for its release, within ten seconds.
        fn hold_a_removal_outside_a_creation(
            fx: &Fixture,
            rel: &'static str,
        ) -> (
            stages::Observing,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let (entered_tx, released) = (Mutex::new(entered_tx), Mutex::new(released));
            let (creating, held) = (AtomicBool::new(false), AtomicBool::new(false));
            let observing = stages::observe(move |at, named, reached| {
                if at != root.as_path() || named != rel {
                    return Ok(());
                }
                match reached {
                    Stage::RemoveBeforeCreate => creating.store(true, Ordering::SeqCst),
                    Stage::Unlink if creating.swap(false, Ordering::SeqCst) => {}
                    Stage::Unlink if !held.swap(true, Ordering::SeqCst) => {
                        let _ = entered_tx.lock().unwrap().send(());
                        let _ = released
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(10));
                    }
                    _ => {}
                }
                Ok(())
            });
            (observing, entered, release)
        }

        /// A push whose repair is `Done` over a slot that then owes the
        /// removal of its old journal leaves that removal owed: a removal
        /// that stalls does not carry the push past its deadline, and the
        /// push is committed in time, its own creation of the journal
        /// replacing what is at the name.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_push_whose_repair_owes_a_journals_removal_is_committed_in_time() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                append(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            assert_eq!(append(&ha, &fx, 1, "Y").await, "Ok(())", "fixture: a delta");
            let (failing, failed) = fail_stage(&fx, Stage::AppendSync, JOURNAL);
            let refused = append(&ha, &fx, 2, "Z").await;
            drop(failing);
            let unsettled = (refused, failed.load(Ordering::SeqCst), seen(&session));
            let deadline = Duration::from_millis(1000);
            fx.registry.test_set_push_deadline(deadline);
            let (_holding, entered, release) = hold_a_removal_outside_a_creation(&fx, JOURNAL);
            let started = Instant::now();
            let pushed = append(&ha, &fx, 2, "W").await;
            let took = started.elapsed();
            let cleanup_held = entered.try_recv().is_ok();
            let _ = release.send(());
            assert_eq!(
                (
                    unsettled,
                    pushed,
                    took < deadline,
                    cleanup_held,
                    session.http_read_view().content,
                    loaded_copy(&fx).await
                ),
                (
                    (
                        "Err(NotRecorded)".to_string(),
                        1,
                        slot_line("unsettled", "own", None, true, false, false) + ", in flight"
                    ),
                    "Ok(())".to_string(),
                    true,
                    false,
                    "helloXYW".to_string(),
                    json!("helloXYW")
                ),
                "((the refusal, its failures, the slot), the next push's answer, answered \
                 within its deadline, a removal outside a creation held meanwhile, the text, \
                 a copy's)"
            );
        }

        /// The text a load over a copy of `fx` taken now serves for `a.md`.
        async fn loaded_copy(fx: &Fixture) -> Value {
            served(&crashed_copy(fx), "a.md").await.1
        }

        /// What the release hook of the next push of `session` reads there:
        /// whether `workspace` still upgrades, and whether `a.md` is marked
        /// by then.
        fn handle_at_release(
            session: &DocSession,
            workspace: std::sync::Weak<Workspace>,
        ) -> std::sync::mpsc::Receiver<(bool, bool)> {
            let (tx, rx) = std::sync::mpsc::channel();
            session.test_on_next_push_release(move |path| {
                let alive = workspace.upgrade();
                let marked = alive
                    .as_deref()
                    .is_some_and(|workspace| recovery::marked(workspace, path));
                let _ = tx.send((alive.is_some(), marked));
            });
            rx
        }

        /// A push whose task owned the fixture's one handle of its workspace
        /// is aborted while its record step is held, so its job's handle is
        /// the last. The job lands, finds the push gone and lets its guard go
        /// with the mark armed: the workspace is still open when the mark is
        /// in the set, and closes after.
        #[tokio::test]
        async fn an_abandoned_jobs_workspace_stays_open_until_its_mark_is_in() {
            let Fixture {
                _cfg,
                root: _root,
                workspace,
                registry,
                ..
            } = fixture(&[("a.md", "hello")]);
            let store = workspace.editor_sessions().unwrap().root().to_path_buf();
            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let (entered_tx, released) = (Mutex::new(entered_tx), Mutex::new(released));
            let held = AtomicBool::new(false);
            let _holding = stages::observe(move |at, named, reached| {
                if at == store.as_path()
                    && named == RECORD
                    && reached == Stage::PublishStart
                    && !held.swap(true, Ordering::SeqCst)
                {
                    let _ = entered_tx.lock().unwrap().send(());
                    let _ = released
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                }
                Ok(())
            });
            let mut handle = registry
                .attach(&workspace, "a.md", "w1", None)
                .await
                .expect("attach");
            let frames = handle.take_frames();
            let at_release = handle_at_release(handle.session(), Arc::downgrade(&workspace));
            let weak = Arc::downgrade(&workspace);
            let pushing = tokio::spawn(async move {
                let _frames = frames;
                let pushed = handle
                    .push(
                        Ok(&workspace),
                        0,
                        None,
                        vec![update("c1", json!([5, [0, "X"]]))],
                    )
                    .await;
                format!("{:?}", pushed.map(|_| ()))
            });
            let reached = tokio::time::timeout(GATE_BOUND, async {
                while entered.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok();
            pushing.abort();
            let cancelled = pushing.await.unwrap_err().is_cancelled();
            let job_only = weak.strong_count();
            let _ = release.send(());
            let read = at_release.recv_timeout(GATE_BOUND);
            let closed = tokio::time::timeout(GATE_BOUND, async {
                while weak.strong_count() > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .is_ok();
            assert_eq!(
                (reached, cancelled, job_only, read, closed),
                (true, true, 2, Ok((true, true)), true),
                "(the step held, the push cancelled, the job's handles of the workspace, \
                 (the workspace open, the path marked) at the slot's release, the workspace \
                 closed after)"
            );
        }

        /// A push's guard whose step was issued, dropped on another thread
        /// with its mark armed as a landed step's result nobody receives is:
        /// the workspace the step was issued into stays open, through the
        /// guard's own handle, until the mark is in the set.
        #[tokio::test]
        async fn a_guard_dropped_with_its_step_issued_keeps_its_workspace_until_its_mark_is_in() {
            let Fixture {
                _cfg,
                root: _root,
                workspace,
                registry,
                ..
            } = fixture(&[("a.md", "hello")]);
            let mut handle = registry
                .attach(&workspace, "a.md", "w1", None)
                .await
                .expect("attach");
            let _frames = handle.take_frames();
            let session = Arc::clone(handle.session());
            let at_release = handle_at_release(&session, Arc::downgrade(&workspace));
            let weak = Arc::downgrade(&workspace);
            let mut held = SlotHeld::new(
                Arc::clone(&session.record_slot).lock_owned().await,
                Arc::clone(&session),
            );
            held.at_release = session.push_hooks.at_release(&session.path);
            held.issue_push(&workspace);
            drop(workspace);
            std::thread::spawn(move || drop(held)).join().unwrap();
            assert_eq!(
                (at_release.recv_timeout(GATE_BOUND), weak.strong_count()),
                (Ok((true, true)), 0),
                "((the workspace open, the path marked) at the slot's release, the handles \
                 left after)"
            );
        }
    }

    // ---- a push is recorded before it is confirmed ------------------------

    mod flush_intent {
        #[cfg(unix)]
        use super::pair_load::{journal_file, StageHold};
        use super::record_slot::pair_on_disk;
        use super::*;
        #[cfg(unix)]
        use chan_workspace::sidecar_store::stages::Stage;

        /// The name of `path`'s record or journal in a store, for a store
        /// seam that names it for the rest of the test process.
        #[cfg(unix)]
        fn store_name(path: &str, suffix: &str) -> &'static str {
            Box::leak(format!("v1/documents/{path}.{suffix}").into_boxed_str())
        }

        /// What `handle`'s push of `text` at the end of its session's text,
        /// at `base`, answers, as its Debug form.
        async fn append(handle: &DocAttachHandle, fx: &Fixture, base: u64, text: &str) -> String {
            let end = handle
                .session()
                .http_read_view()
                .content
                .encode_utf16()
                .count();
            let pushed = handle
                .push(
                    Ok(&fx.workspace),
                    base,
                    None,
                    vec![update("c1", json!([end, [0, text]]))],
                )
                .await;
            format!("{:?}", pushed.map(|_| ()))
        }

        /// `fx`'s session of `path`, whose file holds `hello`, after a push
        /// of `X`: `helloX` at version 1, its record written by the push's
        /// record step, and, with `journal`, a push of `Y` too, `helloXY` at
        /// version 2 in a journal of the slot's own. With the handle, its
        /// frames, drained.
        async fn pushed(
            fx: &Fixture,
            path: &str,
            journal: bool,
        ) -> (
            DocAttachHandle,
            mpsc::UnboundedReceiver<String>,
            Arc<DocSession>,
        ) {
            let (handle, mut frames) = attach(fx, path, "w1", None).await;
            assert_eq!(append(&handle, fx, 0, "X").await, "Ok(())", "fixture: X");
            if journal {
                assert_eq!(append(&handle, fx, 1, "Y").await, "Ok(())", "fixture: Y");
            }
            drain(&mut frames);
            let session = Arc::clone(handle.session());
            (handle, frames, session)
        }

        /// `session`'s flush under its io lock, with no record step after
        /// it: what the store holds once the flush ends is the flush's own.
        #[cfg(unix)]
        async fn flush_alone(session: &Arc<DocSession>, fx: &Fixture) -> bool {
            let io = session.lock_io().await;
            flush_session_locked(session, &fx.workspace, &fx.self_writes, io)
                .await
                .0
        }

        /// The note of the intent `session`'s slot holds.
        #[cfg(unix)]
        fn note(session: &DocSession) -> Option<IntentNote> {
            session
                .record_slot
                .try_lock()
                .expect("no step holds the slot")
                .intent_note()
        }

        /// The intent `path`'s pair in `fx`'s store answers as outstanding
        /// at a load: the journal's last `intent` or `cancel` frame, else the
        /// record's. Read on a copy, since a load sets the store right.
        #[cfg(unix)]
        fn intent_in_store(fx: &Fixture, path: &str) -> Option<journal::Intent> {
            let copy = crashed_copy(fx);
            let loaded = recovery::load(&copy.workspace, RecoveryKind::Document, path)
                .expect("the pair loads");
            match loaded.head {
                Some(head) => head.intent,
                None => loaded.record.and_then(|record| record.intent),
            }
        }

        /// The kinds of the frames of `path`'s journal in `fx`'s store, in
        /// order; none where no journal is there.
        #[cfg(unix)]
        fn journal_kinds(fx: &Fixture, path: &str) -> Vec<String> {
            let Ok(bytes) = std::fs::read(journal_file(fx, path)) else {
                return Vec::new();
            };
            chan_workspace::journal_frames::walk(&bytes)
                .payloads
                .iter()
                .map(|payload| {
                    let frame: Value = serde_json::from_slice(payload).expect("a JSON payload");
                    frame["k"].as_str().unwrap_or_default().to_string()
                })
                .collect()
        }

        /// A load of `path` over `copy` by a fresh registry: the text it
        /// serves, whether the session is dirty or conflicted, its baseline,
        /// the merges the load made and whether a journal is still at the
        /// journal's name.
        #[cfg(unix)]
        async fn loaded_copy(
            copy: &Fixture,
            path: &str,
        ) -> (String, bool, bool, String, usize, bool) {
            let merges = load_merges::watch(path);
            let (handle, _doc) = served(copy, path).await;
            let st = handle.session().lock_state();
            (
                st.text.clone(),
                st.session_state.is_dirty(),
                matches!(st.session_state, SessionState::Conflicted(_)),
                st.baseline.content.clone(),
                merges.try_iter().count(),
                journal_file(copy, path).exists(),
            )
        }

        /// `session`'s flush under its io lock, with no record step after
        /// it, on a task of the test's runtime.
        fn flushing(session: &Arc<DocSession>, fx: &Fixture) -> tokio::task::JoinHandle<bool> {
            let (session, workspace) = (Arc::clone(session), Arc::clone(&fx.workspace));
            tokio::spawn(async move {
                let io = session.lock_io().await;
                flush_session_locked(&session, &workspace, &SelfWrites::new(), io)
                    .await
                    .0
            })
        }

        /// Wait, within the test's bound, for `rx` to say its seam is reached,
        /// without blocking a thread of the runtime.
        async fn reached(rx: &std::sync::mpsc::Receiver<()>) -> bool {
            tokio::time::timeout(GATE_BOUND, async {
                loop {
                    match rx.try_recv() {
                        Ok(()) => return true,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return false,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                }
            })
            .await
            .unwrap_or(false)
        }

        /// `what`, which the test fails rather than waits on past its bound.
        async fn bounded<T>(what: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(GATE_BOUND, what)
                .await
                .expect("it ends within the test's bound")
        }

        #[cfg(unix)]
        use chan_workspace::fs_ops::durability_hooks::{self, ObserverGuard, Op};

        /// Where a writer seam acts on a write of its file.
        #[cfg(unix)]
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum At {
            /// The publication call, which fails `Unknown`.
            Publish,
            /// The sync of the write's temporary, which fails `No`.
            TempSync,
        }

        /// A seam on the writes of one file at the root of a fixture's
        /// workspace, through the writer's observer: it counts their
        /// publication calls, and at the first reach of its point it says it
        /// is there and waits for its answer (`true` fails the operation),
        /// or fails it at once.
        #[cfg(unix)]
        struct WriterSeam {
            publishes: Arc<AtomicUsize>,
            entered: std::sync::mpsc::Receiver<()>,
            answer: std::sync::mpsc::Sender<bool>,
            _observing: ObserverGuard,
        }

        #[cfg(unix)]
        impl WriterSeam {
            /// A seam on `name` in `fx`'s root at `at`: held where `hold`
            /// says so, else failed at once.
            fn new(fx: &Fixture, name: &'static str, at: At, hold: bool) -> Self {
                let root = fx.root.path().to_path_buf();
                let folder = durability_hooks::node(&root).unwrap();
                let publishes = Arc::new(AtomicUsize::new(0));
                let counted = Arc::clone(&publishes);
                let (entered_tx, entered) = std::sync::mpsc::channel();
                let (answer, answered) = std::sync::mpsc::channel::<bool>();
                let (entered_tx, answered) = (Mutex::new(entered_tx), Mutex::new(answered));
                let armed = AtomicBool::new(true);
                let observing = durability_hooks::observe(move |op| {
                    let reached = match op {
                        Op::Publish { dir, leaf } if *dir == folder && leaf == name => {
                            counted.fetch_add(1, Ordering::SeqCst);
                            at == At::Publish
                        }
                        Op::SyncFile(node) if at == At::TempSync => std::fs::read_dir(&root)
                            .is_ok_and(|entries| {
                                entries.flatten().any(|entry| {
                                    entry.file_name() != name
                                        && durability_hooks::node(&entry.path())
                                            .is_ok_and(|found| found == *node)
                                })
                            }),
                        _ => false,
                    };
                    if !reached || !armed.swap(false, Ordering::SeqCst) {
                        return Ok(());
                    }
                    let fail = !hold || {
                        let _ = entered_tx.lock().unwrap().send(());
                        answered
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(10))
                            .unwrap_or(false)
                    };
                    if fail {
                        return Err(std::io::Error::other("injected writer failure"));
                    }
                    Ok(())
                });
                Self {
                    publishes,
                    entered,
                    answer,
                    _observing: observing,
                }
            }

            fn publishes(&self) -> usize {
                self.publishes.load(Ordering::SeqCst)
            }

            /// Let the held operation go on (`fail` false) or fail it.
            fn release(&self, fail: bool) {
                let _ = self.answer.send(fail);
            }
        }

        /// A kill at each step of a plain flush whose head is not moved:
        /// before its intent is synced, and once it is synced with the file
        /// not published, a copy loads the unwritten text over the file's
        /// baseline, the journal of its record's id kept; once the settlement
        /// has removed the record and not yet the journal, the journal alone
        /// is void and the copy loads clean.
        /// None merges an outside edit or enters a conflict, and the copy at
        /// the publication holds the intent in its store.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_kill_at_each_step_of_a_flush_loads_the_acknowledged_text() {
            for (row, name) in [
                ("intent not synced", "kill-before-the-intent-is-synced.md"),
                ("intent synced", "kill-at-the-publication.md"),
                ("record removed", "kill-before-the-journals-removal.md"),
            ] {
                let fx = fixture(&[(name, "hello")]);
                let (_handle, _frames, session) = pushed(&fx, name, false).await;
                let journal = store_name(name, "journal");
                let record = store_name(name, "json");
                let (copy, flushed) = match row {
                    "intent synced" => {
                        let seam = WriterSeam::new(&fx, name, At::Publish, true);
                        let flush = flushing(&session, &fx);
                        assert!(
                            reached(&seam.entered).await,
                            "{row}: the write reached its seam"
                        );
                        let copy = crashed_copy(&fx);
                        assert_eq!(
                            intent_in_store(&copy, name),
                            Some(journal::Intent::of(1, "helloX")),
                            "{row}: the store holds the intent before the publication"
                        );
                        seam.release(false);
                        (copy, bounded(flush).await.unwrap())
                    }
                    _ => {
                        let (stage, rel) = if row == "record removed" {
                            (Stage::Unlink, journal)
                        } else {
                            (Stage::FileSync, journal)
                        };
                        let hold = StageHold::new(&fx, stage, rel, record);
                        let flush = flushing(&session, &fx);
                        assert!(hold.entered(), "{row}: the stage was reached");
                        let copy = crashed_copy(&fx);
                        hold.release();
                        (copy, bounded(flush).await.unwrap())
                    }
                };
                assert!(flushed, "{row}: the flush wrote the file");
                let file = std::fs::read_to_string(copy.root.path().join(name)).unwrap();
                let unwritten = row != "record removed";
                assert_eq!(
                    (file.as_str(), loaded_copy(&copy, name).await),
                    (
                        if unwritten { "hello" } else { "helloX" },
                        (
                            "helloX".to_string(),
                            unwritten,
                            false,
                            if unwritten { "hello" } else { "helloX" }.to_string(),
                            0,
                            unwritten
                        )
                    ),
                    "{row}: (the copy's file, (text, dirty, conflicted, baseline, merges, journal \
                     left))"
                );
            }
        }

        /// A kill once a flush's settlement has rebased the pair over the
        /// published text and before it removed the old journal, a push
        /// having moved the head during the write: a copy loads the pushed
        /// text unwritten over the published one, merges nothing, and the
        /// stale journal is removed.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_kill_between_a_settlements_rebase_and_its_journals_removal_keeps_the_head() {
            let name = "kill-after-the-settlements-rebase.md";
            let fx = fixture(&[(name, "hello")]);
            let (handle, _frames, session) = pushed(&fx, name, false).await;
            let seam = WriterSeam::new(&fx, name, At::Publish, true);
            let flush = flushing(&session, &fx);
            assert!(
                reached(&seam.entered).await,
                "fixture: the write reached its seam"
            );
            assert_eq!(
                append(&handle, &fx, 1, "Y").await,
                "Ok(())",
                "a push during the write"
            );
            let hold = StageHold::new(
                &fx,
                Stage::Unlink,
                store_name(name, "journal"),
                store_name(name, "json"),
            );
            seam.release(false);
            assert!(hold.entered(), "the old journal's removal was reached");
            let copy = crashed_copy(&fx);
            assert!(
                journal_file(&copy, name).exists(),
                "fixture: the old journal is there"
            );
            hold.release();
            assert!(bounded(flush).await.unwrap(), "the flush wrote the file");
            assert_eq!(
                loaded_copy(&copy, name).await,
                (
                    "helloXY".to_string(),
                    true,
                    false,
                    "helloX".to_string(),
                    0,
                    false
                ),
                "(text, dirty, conflicted, baseline, merges, journal left)"
            );
        }

        /// A flush's intent is synced in the store before the writer's
        /// publication call is issued.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_flushs_intent_is_synced_before_its_publication_is_issued() {
            let name = "synced-first.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, true).await;
            let noted = Arc::new(Mutex::new(Vec::new()));
            let store = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let journal = store_name(name, "journal");
            let noting = Arc::clone(&noted);
            let _stages = chan_workspace::sidecar_store::stages::observe(move |at, rel, stage| {
                if at == store.as_path() && rel == journal && stage == Stage::AppendSync {
                    noting.lock().unwrap().push("intent synced");
                }
                Ok(())
            });
            let folder = durability_hooks::node(fx.root.path()).unwrap();
            let noting = Arc::clone(&noted);
            let _writes = durability_hooks::observe(move |op| {
                if matches!(op, Op::Publish { dir, leaf } if *dir == folder && leaf == name) {
                    noting.lock().unwrap().push("publication issued");
                }
                Ok(())
            });
            assert!(bounded(flush_alone(&session, &fx)).await);
            assert_eq!(
                *noted.lock().unwrap(),
                vec!["intent synced", "publication issued"],
                "the order the seams met"
            );
        }

        /// A first attempt the writer answers `No`, its intent open, withdraws
        /// the intent with a `cancel` frame on a current pair with its own
        /// journal: the slot forgets it, the store answers none, the failure
        /// is told and the write's reservation goes. The intent's write and
        /// the cancel's each pass the record gate.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_first_attempt_answered_no_appends_a_cancel() {
            let name = "no-cancel.md";
            let fx = Arc::new(fixture(&[(name, "hello")]));
            let (_handle, mut frames, session) = pushed(&fx, name, true).await;
            let seam = WriterSeam::new(&fx, name, At::TempSync, false);
            let mut writes = 0;
            let flushed = bounded(at_each_record_write(
                &session,
                || {
                    let (session, fx) = (Arc::clone(&session), Arc::clone(&fx));
                    tokio::spawn(async move { flush_alone(&session, &fx).await })
                },
                |_| writes += 1,
            ))
            .await;
            let told = drain(&mut frames)
                .iter()
                .any(|frame| frame["type"] == "flush" && frame["error"].is_string());
            assert_eq!(
                (
                    flushed,
                    seam.publishes(),
                    journal_kinds(&fx, name),
                    note(&session),
                    intent_in_store(&fx, name),
                    told,
                    fx.self_writes.should_suppress(name),
                    session.http_read_view().content,
                    writes,
                ),
                (
                    false,
                    0,
                    vec!["journal", "batch", "intent", "cancel"]
                        .into_iter()
                        .map(String::from)
                        .collect::<Vec<_>>(),
                    None,
                    None,
                    true,
                    false,
                    "helloXY".to_string(),
                    2,
                ),
                "(flushed, publications, journal frames, note, intent in the store, failure \
                 told, reservation held, text, writes past the record gate: the intent's and \
                 the cancel's)"
            );
        }

        /// A write the writer answers `Unknown` keeps its intent, noted maybe
        /// published, keeps the write's self-write reservation and does not
        /// take the write in; the next pass writes no second intent and
        /// issues no writer call.
        #[cfg(unix)]
        #[tokio::test]
        async fn an_unknown_answer_keeps_the_intent_and_no_second_is_written() {
            let name = "unknown.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, false).await;
            let seam = WriterSeam::new(&fx, name, At::Publish, false);
            let flushed = bounded(flush_alone(&session, &fx)).await;
            let taken_in = {
                let st = session.lock_state();
                (st.session_state.is_dirty(), st.baseline.content.clone())
            };
            assert_eq!(
                (
                    flushed,
                    note(&session),
                    fx.self_writes.should_suppress(name),
                    taken_in,
                    intent_in_store(&fx, name),
                ),
                (
                    false,
                    Some(IntentNote::MaybePublished),
                    true,
                    (true, "hello".to_string()),
                    Some(journal::Intent::of(1, "helloX")),
                ),
                "(flushed, note, reservation held, (dirty, baseline), intent in the store)"
            );
            backdate_dirty(&session);
            bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
            assert_eq!(
                (seam.publishes(), journal_kinds(&fx, name), note(&session)),
                (
                    1,
                    vec!["journal".to_string(), "intent".to_string()],
                    Some(IntentNote::MaybePublished)
                ),
                "after a pass: (publications, journal frames, note)"
            );
        }

        /// Every record written while a flush's intent is outstanding carries
        /// it: a rebase during the file's write, and a push's record step
        /// there; once the publication is settled the record carries none.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_record_written_during_the_write_carries_the_intent() {
            let name = "carried.md";
            let fx = fixture(&[(name, "hello")]);
            let (handle, _frames, session) = pushed(&fx, name, false).await;
            let seam = WriterSeam::new(&fx, name, At::Publish, true);
            let flush = flushing(&session, &fx);
            assert!(
                reached(&seam.entered).await,
                "fixture: the write reached its seam"
            );
            let intent = Some(journal::Intent::of(1, "helloX"));
            let record_intent =
                |fx: &Fixture| match recovery::read(&fx.workspace, RecoveryKind::Document, name) {
                    Ok(recovery::Stored::Record(record)) => {
                        (record.authority.version, record.intent.clone())
                    }
                    _ => panic!("the store holds no record"),
                };
            bounded(session.persist_record(&fx.workspace))
                .await
                .unwrap();
            let rebased = record_intent(&fx);
            let (failing, failed) =
                super::pair_load::fail_stage(&fx, Stage::Create, store_name(name, "journal"));
            let pushed = append(&handle, &fx, 1, "Y").await;
            drop(failing);
            let recorded = record_intent(&fx);
            seam.release(false);
            assert!(bounded(flush).await.unwrap(), "the flush wrote the file");
            assert_eq!(
                (
                    rebased,
                    pushed.as_str(),
                    failed.load(Ordering::SeqCst),
                    recorded,
                    record_intent(&fx),
                    note(&session),
                ),
                (
                    (1, intent.clone()),
                    "Ok(())",
                    1,
                    (2, intent),
                    (2, None),
                    None
                ),
                "(the rebase's record, the push, its creation failed, the push's record, the \
                 settled record, note)"
            );
        }

        /// A write answered `No` while its slot is unsettled, a record step
        /// left in flight by its dropped caller, appends no `cancel`: the
        /// withdrawal is the slot's repair, whose record carries no intent.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_no_over_an_unsettled_slot_appends_no_cancel_and_repairs_with_no_intent() {
            let name = "unsettled-no.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, true).await;
            let seam = WriterSeam::new(&fx, name, At::TempSync, true);
            let flush = flushing(&session, &fx);
            assert!(
                reached(&seam.entered).await,
                "fixture: the write reached its seam"
            );
            let hold = StageHold::new(
                &fx,
                Stage::PublishStart,
                store_name(name, "json"),
                store_name(name, "json"),
            );
            let rebase = {
                let (session, workspace) = (Arc::clone(&session), Arc::clone(&fx.workspace));
                tokio::spawn(async move { session.persist_record(&workspace).await })
            };
            assert!(
                hold.entered(),
                "fixture: the rebase reached its publication"
            );
            rebase.abort();
            let _ = rebase.await;
            hold.release();
            let free = tokio::time::timeout(GATE_BOUND, session.record_slot.lock())
                .await
                .map(|slot| slot.in_flight)
                .ok();
            assert_eq!(
                free,
                Some(true),
                "fixture: the rebase's job left its step in flight"
            );
            seam.release(true);
            assert!(!bounded(flush).await.unwrap(), "the write failed");
            assert_eq!(
                (
                    journal_kinds(&fx, name).contains(&"cancel".to_string()),
                    intent_in_store(&fx, name),
                    note(&session),
                    pair_on_disk(&fx, name)
                        .0
                        .map(|(text, version, _)| (text, version)),
                ),
                (false, None, None, Some(("helloXY".to_string(), 2))),
                "(a cancel appended, intent in the store, note, the record)"
            );
        }

        /// An answer `No` to a write whose intent is noted maybe published
        /// appends no `cancel` and keeps the intent.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_no_to_a_maybe_published_intent_appends_no_cancel() {
            let name = "maybe-no.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, true).await;
            let seam = WriterSeam::new(&fx, name, At::TempSync, true);
            let flush = flushing(&session, &fx);
            assert!(
                reached(&seam.entered).await,
                "fixture: the write reached its seam"
            );
            bounded(session.record_slot.lock())
                .await
                .intent
                .as_mut()
                .expect("fixture: the intent is outstanding")
                .note = IntentNote::MaybePublished;
            seam.release(true);
            assert!(!bounded(flush).await.unwrap(), "the write failed");
            assert_eq!(
                (
                    journal_kinds(&fx, name),
                    note(&session),
                    intent_in_store(&fx, name)
                ),
                (
                    vec!["journal", "batch", "intent"]
                        .into_iter()
                        .map(String::from)
                        .collect::<Vec<_>>(),
                    Some(IntentNote::MaybePublished),
                    Some(journal::Intent::of(2, "helloXY"))
                ),
                "(journal frames, note, intent in the store)"
            );
        }

        /// A flush stopped with its runtime after its intent and before the
        /// writer's answer leaves the intent open with no flush running: the
        /// next pass notes it maybe published, issues no writer call and
        /// takes no new capture.
        #[cfg(unix)]
        #[test]
        fn an_open_intent_found_with_no_flush_running_is_noted_maybe_published() {
            let name = "stopped.md";
            let main = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let stopping = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = main.block_on(pushed(&fx, name, false));
            let seam = WriterSeam::new(&fx, name, At::Publish, true);
            {
                let (session, workspace) = (Arc::clone(&session), Arc::clone(&fx.workspace));
                stopping.spawn(async move {
                    flush_session(&session, &workspace, &SelfWrites::new()).await
                });
            }
            assert!(
                seam.entered.recv_timeout(GATE_BOUND).is_ok(),
                "fixture: the write reached its seam"
            );
            stopping.shutdown_background();
            seam.release(true);
            main.block_on(async {
                assert!(
                    io_free(&session.io_lock).await,
                    "fixture: the io lock is free"
                );
                assert_eq!(note(&session), Some(IntentNote::Open), "fixture: left open");
                backdate_dirty(&session);
                bounded(fx.registry.flush_pass(&fx.workspace, &fx.self_writes)).await;
                assert_eq!(
                    (
                        note(&session),
                        seam.publishes(),
                        journal_kinds(&fx, name),
                        intent_in_store(&fx, name)
                    ),
                    (
                        Some(IntentNote::MaybePublished),
                        1,
                        vec!["journal".to_string(), "intent".to_string()],
                        Some(journal::Intent::of(1, "helloX"))
                    ),
                    "(note, publications, journal frames, intent in the store)"
                );
            });
        }

        /// A caller dropped during the file's write cancels nothing of the
        /// flush: with the flusher's tick stopped, the write is taken in, its
        /// settlement removes the pair, and the io lock is free afterwards.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_flushs_tail_lands_once_its_caller_is_dropped() {
            let name = "dropped.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, false).await;
            let (held, gate) = HeldWrite::new();
            session.test_hold_in_next_write(gate);
            let caller = flushing(&session, &fx);
            assert!(held.entered(), "fixture: the write reached its gate");
            caller.abort();
            let _ = caller.await;
            let _ = held.release.send(());
            assert!(io_free(&session.io_lock).await, "the io lock is free");
            let st = session.lock_state();
            assert_eq!(
                (
                    st.session_state.is_dirty(),
                    st.baseline.content.as_str(),
                    pair_on_disk(&fx, name),
                    fx.workspace.read_text(name).unwrap(),
                ),
                (false, "helloX", (None, false), "helloX".to_string()),
                "(dirty, baseline, the pair, the file)"
            );
        }

        /// With a push's step held, a flush whose file is published moves
        /// neither the baseline nor the budget until the push has settled.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_publication_waits_for_a_pushs_step_before_it_moves_the_baseline() {
            let name = "waits.md";
            let fx = fixture(&[(name, "hello")]);
            let (handle, _frames, session) = pushed(&fx, name, false).await;
            let (held, gate) = HeldWrite::new();
            session.test_hold_in_next_write(gate);
            let flush = flushing(&session, &fx);
            assert!(held.entered(), "fixture: the write reached its gate");
            let hold = StageHold::new(
                &fx,
                Stage::AppendSync,
                store_name(name, "journal"),
                store_name(name, "json"),
            );
            let push = {
                let workspace = Arc::clone(&fx.workspace);
                tokio::spawn(async move {
                    handle
                        .push(
                            Ok(&workspace),
                            1,
                            None,
                            vec![update("c1", json!([6, [0, "Y"]]))],
                        )
                        .await
                        .map(|_| ())
                })
            };
            assert!(hold.entered(), "fixture: the push's step is held");
            let budget = session.lock_state().write_budget;
            assert!(
                held.release_and_end(),
                "the flush has the writer's answer and takes the slot next"
            );
            let during = {
                let st = session.lock_state();
                (
                    st.baseline.content.clone(),
                    st.baseline.authority_version,
                    st.write_budget == budget,
                    fx.workspace.read_text(name).unwrap(),
                )
            };
            hold.release();
            let pushed = bounded(push).await.unwrap();
            assert!(bounded(flush).await.unwrap(), "the flush wrote the file");
            let after = {
                let st = session.lock_state();
                (
                    st.baseline.content.clone(),
                    st.baseline.authority_version,
                    st.text.clone(),
                )
            };
            assert_eq!(
                (during, format!("{pushed:?}"), after),
                (
                    ("hello".to_string(), 0, true, "helloX".to_string()),
                    "Ok(())".to_string(),
                    ("helloX".to_string(), 1, "helloXY".to_string())
                ),
                "((baseline, its version, budget kept, file) while the push is held, the push, \
                 (baseline, its version, text) after)"
            );
        }

        /// On a runtime whose blocking pool has one thread a document, each
        /// flush's file write held on one, and a push to each document whose
        /// job queues behind them holding its slot: once the writes are let
        /// go, every push and every flush finishes, within a watchdog.
        #[test]
        fn flushes_and_pushes_finish_with_every_blocking_thread_held() {
            const DOCUMENTS: usize = 2;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(DOCUMENTS)
                .enable_all()
                .build()
                .unwrap();
            let names = ["pool-a.md", "pool-b.md"];
            let fx = Arc::new(fixture(&[(names[0], "hello"), (names[1], "hello")]));
            let ended = runtime.block_on(async {
                fx.registry.test_set_push_deadline(Duration::from_secs(60));
                let mut handles = Vec::new();
                let mut gates = Vec::new();
                let mut flushes = Vec::new();
                for name in names {
                    let (handle, _frames, session) = pushed(&fx, name, false).await;
                    let (held, gate) = HeldWrite::new();
                    session.test_hold_in_next_write(gate);
                    flushes.push(flushing(&session, &fx));
                    handles.push(handle);
                    gates.push(held);
                }
                for held in &gates {
                    assert!(
                        reached(&held.entered).await,
                        "fixture: a write holds a thread"
                    );
                }
                let pushes: Vec<_> = handles
                    .into_iter()
                    .map(|handle| {
                        let workspace = Arc::clone(&fx.workspace);
                        tokio::spawn(async move {
                            handle
                                .push(
                                    Ok(&workspace),
                                    1,
                                    None,
                                    vec![update("c1", json!([6, [0, "Y"]]))],
                                )
                                .await
                                .map(|_| ())
                        })
                    })
                    .collect();
                // Each push takes its slot and queues its job behind the
                // held writes.
                let slots_held = tokio::time::timeout(GATE_BOUND, async {
                    while names.iter().any(|name| {
                        fx.registry
                            .get(name)
                            .is_some_and(|session| session.record_slot.try_lock().is_ok())
                    }) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .is_ok();
                assert!(slots_held, "fixture: each push holds its slot");
                for held in &gates {
                    let _ = held.release.send(());
                }
                tokio::time::timeout(Duration::from_secs(30), async {
                    let mut ended = Vec::new();
                    for push in pushes {
                        ended.push(format!("{:?}", push.await.unwrap()));
                    }
                    for flush in flushes {
                        ended.push(format!("{:?}", bounded(flush).await.unwrap()));
                    }
                    ended
                })
                .await
                .ok()
            });
            runtime.shutdown_background();
            assert_eq!(
                ended,
                Some(vec![
                    "Ok(())".to_string(),
                    "Ok(())".to_string(),
                    "true".to_string(),
                    "true".to_string()
                ]),
                "every push and every flush finished by the watchdog"
            );
        }

        /// A creation of the intent's journal that is not `Done` (a folder
        /// at the journal's name, over a current pair with no journal) falls
        /// back to a rebase that carries the intent, as a push's creation
        /// does, and the file is written.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_journal_creation_not_done_falls_back_to_a_rebase_that_carries_the_intent() {
            let name = "journal-not-a-file.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, false).await;
            let on_record = || match recovery::read(&fx.workspace, RecoveryKind::Document, name) {
                Ok(recovery::Stored::Record(record)) => (record.journal, record.intent),
                _ => panic!("the store holds no record"),
            };
            let (before, _) = on_record();
            std::fs::create_dir_all(journal_file(&fx, name)).unwrap();
            let seam = WriterSeam::new(&fx, name, At::Publish, true);
            let flush = flushing(&session, &fx);
            assert!(reached(&seam.entered).await, "the write reached its seam");
            let (id, intent) = on_record();
            seam.release(false);
            let flushed = bounded(flush).await.unwrap();
            assert_eq!(
                (
                    id != before,
                    intent,
                    flushed,
                    fx.workspace.read_text(name).unwrap()
                ),
                (
                    true,
                    Some(journal::Intent::of(1, "helloX")),
                    true,
                    "helloX".to_string()
                ),
                "(a new record at the publication, the intent it carries, flushed, the file)"
            );
        }

        /// Whether `session`'s outstanding intent is a conflict's overwrite.
        #[cfg(unix)]
        fn overwrite_flag(session: &DocSession) -> Option<bool> {
            session
                .record_slot
                .try_lock()
                .expect("no step holds the slot")
                .intent
                .as_ref()
                .map(|held| held.overwrite)
        }

        /// The slot says whether its intent is a conflict's overwrite: yes
        /// for an overwrite's flush, no for a plain flush.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_intent_says_whether_its_flush_is_an_overwrite() {
            let plain = "plain-intent.md";
            let fx = Arc::new(fixture(&[(plain, "hello")]));
            let (_handle, _frames, session) = pushed(&fx, plain, false).await;
            let seam = WriterSeam::new(&fx, plain, At::Publish, true);
            let flush = flushing(&session, &fx);
            assert!(reached(&seam.entered).await, "fixture: the plain write");
            let of_a_plain_flush = overwrite_flag(&session);
            seam.release(false);
            assert!(bounded(flush).await.unwrap(), "the plain flush wrote");

            let chosen = "overwrite-intent.md";
            fx.workspace.write_text(chosen, "alpha\nbeta\n").unwrap();
            let (_handle, _frames) = attach(&fx, chosen, "w1", None).await;
            let session = fx.registry.get(chosen).expect("fixture: the session");
            session.apply_replace("c1", "alpha local\nbeta\n").unwrap();
            fx.external_write(chosen, "alpha disk\nbeta\n");
            let stat = fx.workspace.stat(chosen).unwrap();
            session
                .merge_disk_now("alpha disk\nbeta\n".to_string(), &stat, true, true)
                .await;
            assert!(
                session.conflict_baseline().is_some(),
                "fixture: the session holds a conflict"
            );
            let seam = WriterSeam::new(&fx, chosen, At::Publish, true);
            let overwrite = {
                let (session, fx) = (Arc::clone(&session), Arc::clone(&fx));
                tokio::spawn(async move {
                    session
                        .overwrite_conflict(
                            &fx.workspace,
                            &fx.self_writes,
                            fx.registry.freezes(),
                            &ChosenOver::UNNAMED,
                        )
                        .await
                })
            };
            assert!(
                reached(&seam.entered).await,
                "fixture: the overwrite's write"
            );
            let of_an_overwrite = overwrite_flag(&session);
            seam.release(false);
            let resolved = bounded(overwrite).await.unwrap();
            assert_eq!(
                (of_a_plain_flush, of_an_overwrite, format!("{resolved:?}")),
                (Some(false), Some(true), "Resolved".to_string()),
                "(a plain flush's flag, an overwrite's flag, the overwrite's answer)"
            );
        }

        /// A session built over a slot that holds an intent says so in its
        /// state, so the flusher's pass settles it.
        #[test]
        fn a_slot_installed_holding_an_intent_makes_its_session_due() {
            let name = "installed.md";
            let fx = fixture(&[(name, "hello")]);
            let stat = fx.workspace.stat(name).unwrap();
            let mut session = DocSession::new(name, "hello".to_string(), &stat);
            let before = session.lock_state().intent_outstanding;
            session.set_record_slot(RecordSlot {
                intent: Some(Box::new(SlotIntent {
                    intent: journal::Intent::of(0, "hello"),
                    bytes: Arc::from("hello"),
                    overwrite: false,
                    over: Over::Baseline("hello".to_string()),
                    note: IntentNote::MaybePublished,
                })),
                ..RecordSlot::absent()
            });
            assert_eq!(
                (before, session.lock_state().intent_outstanding),
                (false, true),
                "(due before the slot, due after it)"
            );
        }

        /// The file a flush publishes holds exactly the bytes its intent
        /// names, by length and SHA-256, for a text with characters past
        /// ASCII and no final line end, and for one with a final line end.
        /// The intent is read from a copy of the store taken while the write
        /// is held.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_file_holds_exactly_the_bytes_its_intent_names() {
            use sha2::{Digest, Sha256};
            for (name, text) in [
                (
                    "no-final-line-end.md",
                    "h\u{e9}llo, w\u{f6}rld \u{1f600}\nthe last line",
                ),
                ("final-line-end.md", "alpha\nbeta\n"),
            ] {
                let fx = fixture(&[(name, "hello")]);
                let (handle, _frames) = attach(&fx, name, "w1", None).await;
                let session = Arc::clone(handle.session());
                session.apply_replace("c1", text).unwrap();
                let seam = WriterSeam::new(&fx, name, At::Publish, true);
                let flush = flushing(&session, &fx);
                assert!(
                    reached(&seam.entered).await,
                    "{name}: the write reached its seam"
                );
                let intent = intent_in_store(&fx, name).expect("the store holds the intent");
                seam.release(false);
                assert!(
                    bounded(flush).await.unwrap(),
                    "{name}: the flush wrote the file"
                );
                let bytes = std::fs::read(fx.root.path().join(name)).unwrap();
                let sha256: String = Sha256::digest(&bytes)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                assert_eq!(
                    (bytes.len() as u64, sha256, intent.version),
                    (intent.len, intent.sha256.clone(), 1),
                    "{name}: (the file's length, its SHA-256, the version) against the intent's"
                );
            }
        }

        /// `session`'s whole-text write of `text`, by a page that read the
        /// session's text now, naming no file token, as its answer.
        #[cfg(unix)]
        async fn whole_text(fx: &Fixture, session: &Arc<DocSession>, text: &str) -> String {
            let view = session.http_write_view();
            let preconditions = WritePreconditions {
                authority_version: Some(view.authority_version),
                authority_epoch: view.epoch,
                base_sha256: Some(chan_workspace::loaded_text_sha256(
                    &session.http_read_view().content,
                )),
                arrived: Some(Instant::now()),
                ..WritePreconditions::default()
            };
            let written = bounded(session.apply_http_replace(
                &fx.workspace,
                "$http",
                text,
                preconditions,
                fx.registry.freezes(),
                fx.registry.write_deadline(Instant::now()),
            ))
            .await;
            match written {
                Ok(HttpReplaceOutcome::Applied { version }) => format!("applied at {version}"),
                Ok(_) => "another answer".to_string(),
                Err(error) => format!("{error:?}"),
            }
        }

        /// The version and the intent of the record at `path`'s name in
        /// `fx`'s store.
        #[cfg(unix)]
        fn record_intent(fx: &Fixture, path: &str) -> (u64, Option<journal::Intent>) {
            match recovery::read(&fx.workspace, RecoveryKind::Document, path) {
                Ok(recovery::Stored::Record(record)) => (record.authority.version, record.intent),
                _ => panic!("the store holds no record"),
            }
        }

        /// A whole-text write taken while a flush's file write is held, its
        /// intent open, leaves the intent outstanding and carries it on
        /// record. The pair is current carrying the intent, so the write
        /// takes a delta: over the intent's own journal it appends its batch
        /// after the `intent` frame, which stays the journal's outstanding
        /// intent; over an intent the record carries, with no journal, its
        /// journal's creation fails here and it takes the record step, whose
        /// record carries the intent.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_whole_text_write_during_a_flushs_write_keeps_its_intent_outstanding() {
            for (case, name) in [
                ("delta", "write-delta-over-an-intent.md"),
                ("record step", "write-record-over-an-intent.md"),
            ] {
                let fx = fixture(&[(name, "hello")]);
                let (_handle, _frames, session) = pushed(&fx, name, false).await;
                if case == "record step" {
                    // An unsettled slot: the intent goes by a rebase, which
                    // leaves no journal.
                    session.test_mark_record_pending();
                }
                let seam = WriterSeam::new(&fx, name, At::Publish, true);
                let flush = flushing(&session, &fx);
                assert!(
                    reached(&seam.entered).await,
                    "{case}: fixture: the write reached its seam"
                );
                let (failing, failed) =
                    super::pair_load::fail_stage(&fx, Stage::Create, store_name(name, "journal"));
                let written = whole_text(&fx, &session, "helloW").await;
                drop(failing);
                let seen = (
                    written,
                    failed.load(Ordering::SeqCst),
                    journal_kinds(&fx, name),
                    record_intent(&fx, name),
                    intent_in_store(&fx, name),
                    note(&session),
                );
                seam.release(false);
                assert!(
                    bounded(flush).await.unwrap(),
                    "{case}: the flush wrote the file"
                );
                let intent = Some(journal::Intent::of(1, "helloX"));
                let expected = if case == "delta" {
                    (
                        "applied at 2".to_string(),
                        0,
                        vec!["journal".to_string(), "intent".into(), "batch".into()],
                        (1, None),
                        intent.clone(),
                        Some(IntentNote::Open),
                    )
                } else {
                    (
                        "applied at 2".to_string(),
                        1,
                        Vec::new(),
                        (2, intent.clone()),
                        intent,
                        Some(IntentNote::Open),
                    )
                };
                assert_eq!(
                    seen, expected,
                    "{case}: (the write, its creations failed, the journal's frames, the \
                     record's (version, intent), the intent in the store, the note)"
                );
            }
        }

        /// A whole-text write taken after a flush's writer answered
        /// `Unknown` (the intent maybe published) is recorded and applied,
        /// its record carries the intent, and the intent stays outstanding.
        #[cfg(unix)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_whole_text_write_after_an_unknown_answer_carries_the_intent() {
            let name = "write-after-unknown.md";
            let fx = fixture(&[(name, "hello")]);
            let (_handle, _frames, session) = pushed(&fx, name, false).await;
            session.test_mark_record_pending();
            let seam = WriterSeam::new(&fx, name, At::Publish, false);
            let flushed = bounded(flush_alone(&session, &fx)).await;
            let (failing, failed) =
                super::pair_load::fail_stage(&fx, Stage::Create, store_name(name, "journal"));
            let written = whole_text(&fx, &session, "helloW").await;
            drop(failing);
            let intent = Some(journal::Intent::of(1, "helloX"));
            assert_eq!(
                (
                    flushed,
                    seam.publishes(),
                    written,
                    failed.load(Ordering::SeqCst),
                    record_intent(&fx, name),
                    intent_in_store(&fx, name),
                    note(&session),
                    session.http_read_view().content,
                ),
                (
                    false,
                    1,
                    "applied at 2".to_string(),
                    1,
                    (2, intent.clone()),
                    intent,
                    Some(IntentNote::MaybePublished),
                    "helloW".to_string(),
                ),
                "(flushed, publications, the write, creations failed, the record's (version, \
                 intent), the intent in the store, the note, the text)"
            );
        }
    }

    mod push_step {
        use super::pair_load::{fail_stage, journal_file, StageHold};
        use super::record_slot::{pair_on_disk, seen, slot_line};
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};

        const RECORD: &str = "v1/documents/a.md.json";
        const JOURNAL: &str = "v1/documents/a.md.journal";

        /// The frame types `rx` holds now, in order.
        fn kinds(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
            drain(rx)
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or("").to_string())
                .collect()
        }

        /// What `handle`'s push of `text` at the end of the text, at `base`,
        /// answers, as its Debug form.
        async fn append(handle: &DocAttachHandle, fx: &Fixture, base: u64, text: &str) -> String {
            let end = handle
                .session()
                .http_read_view()
                .content
                .encode_utf16()
                .count();
            let pushed = handle
                .push(
                    Ok(&fx.workspace),
                    base,
                    None,
                    vec![update("c1", json!([end, [0, text]]))],
                )
                .await;
            format!("{:?}", pushed.map(|_| ()))
        }

        /// The text a load over a copy of `fx` taken now serves for `a.md`.
        async fn loaded_copy(fx: &Fixture) -> Value {
            let copy = crashed_copy(fx);
            served(&copy, "a.md").await.1
        }

        /// While a push's step is held in the store nothing of the push is
        /// served: no echo, update or `push-ok` is queued to either
        /// attachment, and an attach, a pull and an HTTP read serve the text
        /// before it. Once the step lands, the push commits.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn nothing_of_a_push_is_served_while_its_step_is_held() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            let (hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
            drain(&mut rxa);
            drain(&mut rxb);
            let session = Arc::clone(ha.session());
            let hold = StageHold::new(&fx, Stage::PublishStart, RECORD, RECORD);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move {
                    let pushed = append(&ha, &fx, 0, "X").await;
                    (ha, pushed)
                })
            };
            let entered = hold.entered();
            hb.pull(0, Some("another object"));
            let pulled = drain(&mut rxb);
            let (_hc, attached) = served(&fx, "a.md").await;
            let while_held = (
                entered,
                kinds(&mut rxa),
                pulled
                    .iter()
                    .map(|frame| (frame["type"].clone(), frame["doc"].clone()))
                    .collect::<Vec<_>>(),
                attached,
                session.http_read_view().content,
            );
            hold.release();
            let (_ha, pushed) = tokio::time::timeout(Duration::from_secs(10), pushing)
                .await
                .expect("the push ends once its step is let go")
                .unwrap();
            assert_eq!(
                (
                    while_held,
                    pushed,
                    kinds(&mut rxa),
                    kinds(&mut rxb),
                    session.http_read_view().content
                ),
                (
                    (
                        true,
                        vec![],
                        vec![(json!("snapshot"), json!("hello"))],
                        json!("hello"),
                        "hello".to_string()
                    ),
                    "Ok(())".to_string(),
                    vec!["updates".to_string(), "push-ok".to_string()],
                    vec!["updates".to_string()],
                    "helloX".to_string()
                ),
                "(while the step is held (it is held, the pusher's frames, a pull, an \
                 attach, an HTTP read), the push, then the pusher's and the peer's frames \
                 and the HTTP read)"
            );
        }

        /// A step that is not done refuses the push: the text, the version,
        /// the log and the frames are untouched, and so is the slot but for
        /// the fault it notes. Once the store takes it, the same push lands.
        #[tokio::test]
        async fn a_step_not_done_refuses_the_push_and_leaves_the_session_as_it_was() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
            drain(&mut rxa);
            drain(&mut rxb);
            let session = Arc::clone(ha.session());
            let state = |session: &DocSession| {
                let st = session.lock_state();
                (
                    st.text.clone(),
                    st.version,
                    st.log.len(),
                    st.session_state.is_dirty(),
                )
            };
            let (failing, fired) = fail_stage(&fx, Stage::PublishStart, RECORD);
            let refused = append(&ha, &fx, 0, "X").await;
            drop(failing);
            let after_refusal = (
                refused,
                fired.load(Ordering::SeqCst),
                state(&session),
                kinds(&mut rxa),
                kinds(&mut rxb),
                seen(&session),
                pair_on_disk(&fx, "a.md"),
            );
            let landed = append(&ha, &fx, 0, "X").await;
            assert_eq!(
                (
                    after_refusal,
                    landed,
                    state(&session),
                    kinds(&mut rxa),
                    pair_on_disk(&fx, "a.md").0.map(|(text, at, _)| (text, at))
                ),
                (
                    (
                        "Err(NotRecorded)".to_string(),
                        1,
                        ("hello".to_string(), 0, 0, false),
                        vec![],
                        vec![],
                        slot_line("absent", "none", None, true, false, false),
                        (None, false)
                    ),
                    "Ok(())".to_string(),
                    ("helloX".to_string(), 1, 1, true),
                    vec!["updates".to_string(), "push-ok".to_string()],
                    Some(("helloX".to_string(), 1))
                ),
                "(the refusal, the failures injected, the session, the pusher's and the \
                 peer's frames, the slot and the pair; then the same push, the session, \
                 the pusher's frames and the record)"
            );
        }

        /// A delta whose outcome is unknown (its append's sync fails) refuses
        /// the push and leaves the slot unsettled. The next push repairs the
        /// pair from the committed head before its own step, so a load over a
        /// copy taken after the repair never serves the refused batch, and
        /// then it lands.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_delta_whose_outcome_is_unknown_is_refused_and_the_next_push_repairs_first() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                append(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            assert_eq!(append(&ha, &fx, 1, "Y").await, "Ok(())", "fixture: a delta");
            let (failing, fired) = fail_stage(&fx, Stage::AppendSync, JOURNAL);
            let refused = append(&ha, &fx, 2, "Z").await;
            drop(failing);
            let after_refusal = (
                refused,
                fired.load(Ordering::SeqCst),
                session.http_read_view().content,
                seen(&session),
            );
            let hold = StageHold::new(&fx, Stage::Create, JOURNAL, JOURNAL);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { append(&ha, &fx, 2, "W").await })
            };
            let entered = hold.entered();
            let after_repair = loaded_copy(&fx).await;
            hold.release();
            let landed = tokio::time::timeout(Duration::from_secs(10), pushing)
                .await
                .expect("the push ends once its step is let go")
                .unwrap();
            assert_eq!(
                (
                    after_refusal,
                    entered,
                    after_repair,
                    landed,
                    session.http_read_view().content,
                    loaded_copy(&fx).await
                ),
                (
                    (
                        "Err(NotRecorded)".to_string(),
                        1,
                        "helloXY".to_string(),
                        slot_line("unsettled", "own", None, true, false, false) + ", in flight"
                    ),
                    true,
                    json!("helloXY"),
                    "Ok(())".to_string(),
                    "helloXYW".to_string(),
                    json!("helloXYW")
                ),
                "(the refusal, the failures injected, the text, the slot; the next push's \
                 journal is being created, a copy then, its answer, the text and a copy \
                 after it)"
            );
        }

        /// A test's ends of a [`RecordGate`]: the step says it is there, then
        /// waits for its release.
        fn record_gate() -> (
            RecordGate,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (entered, at_gate) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            (
                RecordGate {
                    entered,
                    release: released,
                },
                at_gate,
                release,
            )
        }

        /// Whether a `batch` frame of the journal `bytes` carries an update
        /// that inserts `text`, read frame by frame: a byte of a frame's
        /// length or check is never taken for a batch's text.
        fn batch_inserts(bytes: &[u8], text: &str) -> bool {
            chan_workspace::journal_frames::walk(bytes)
                .payloads
                .iter()
                .filter_map(|payload| serde_json::from_slice::<Value>(payload).ok())
                .filter(|frame| frame["k"] == "batch")
                .filter_map(|frame| {
                    serde_json::from_value::<Vec<UpdateJson>>(frame["updates"].clone()).ok()
                })
                .flatten()
                .any(|update| {
                    update.changes.sections.iter().any(|section| {
                        matches!(section, Section::Edit { lines, .. } if lines.join("\n").contains(text))
                    })
                })
        }

        /// The journal's batches are read by their frames: a batch that
        /// inserts the text is found, and a journal without one is not taken
        /// for one, even where a frame's length or check bytes hold the text's
        /// byte.
        #[test]
        fn a_journals_batch_is_found_by_its_frames_and_not_by_its_bytes() {
            let built = |id: &str, inserted: &str| {
                let mut bytes = journal::start(id, 2).unwrap();
                let update = update("c1", json!([7, [0, inserted]]));
                let text = format!("helloXY{inserted}");
                bytes.extend(journal::batch_frame(2, &[update], &text).unwrap());
                bytes
            };
            // A frame's check differs with the id the journal names: one of
            // these ids makes a length or check byte equal `Z`.
            let without = (0..10_000)
                .map(|_| built(&journal::new_id(), "W"))
                .find(|bytes| bytes.contains(&b'Z'))
                .expect("some id gives a header byte `Z`");
            assert_eq!(
                (
                    batch_inserts(&built(&journal::new_id(), "Z"), "Z"),
                    batch_inserts(&without, "Z"),
                    batch_inserts(&without, "W")
                ),
                (true, false, true),
                "(a batch that inserts Z, a journal whose bytes hold Z and whose batch inserts \
                 W, read for Z and for W)"
            );
        }

        /// A push whose step is held past its deadline is answered
        /// `not-recorded` by it while another attachment's push waits for the
        /// slot. Its late landing is left in flight under the guard its job
        /// holds, so the waiting push repairs the pair before its own step and
        /// never appends at the first push's base, and a copy taken after
        /// serves the second push and not the first. A push whose step is
        /// `Done` keeps the guard through its commit: another push waiting
        /// meanwhile meets the committed head.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_step_held_past_the_deadline_is_refused_and_its_late_landing_voided() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let (hb, _rxb) = attach(&fx, "a.md", "w2", None).await;
            let session = Arc::clone(ha.session());
            let (ha, hb) = (Arc::new(ha), Arc::new(hb));
            let spawn_append = |handle: &Arc<DocAttachHandle>, base: u64, text: &'static str| {
                let (fx, handle) = (Arc::clone(&fx), Arc::clone(handle));
                tokio::spawn(async move {
                    let started = Instant::now();
                    let pushed = append(&handle, &fx, base, text).await;
                    (pushed, started.elapsed())
                })
            };
            assert_eq!(
                append(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            assert_eq!(append(&ha, &fx, 1, "Y").await, "Ok(())", "fixture: a delta");

            fx.registry
                .test_set_push_deadline(Duration::from_millis(300));
            let hold = StageHold::new(&fx, Stage::AppendSync, JOURNAL, JOURNAL);
            let first = spawn_append(&ha, 2, "Z");
            let entered = hold.entered();
            fx.registry.test_set_push_deadline(Duration::from_secs(30));
            let second = spawn_append(&hb, 2, "W");
            let first = tokio::time::timeout(Duration::from_secs(5), first).await;
            assert!(first.is_ok(), "the first push is answered by its deadline");
            let (first, took) = first.unwrap().unwrap();
            let waiting = !second.is_finished();
            hold.release();
            let (second, _) = tokio::time::timeout(Duration::from_secs(10), second)
                .await
                .expect("the second push ends")
                .unwrap();
            let journal = std::fs::read(journal_file(&fx, "a.md")).unwrap_or_default();
            assert_eq!(
                (
                    entered,
                    first,
                    took < Duration::from_secs(3),
                    waiting,
                    second,
                    batch_inserts(&journal, "Z"),
                    loaded_copy(&fx).await
                ),
                (
                    true,
                    "Err(NotRecorded)".to_string(),
                    true,
                    true,
                    "Ok(())".to_string(),
                    false,
                    json!("helloXYW")
                ),
                "(the first step held, the first answer, in time, the second waiting \
                 then, its answer, the journal holds the first's batch, a copy's text)"
            );

            let (gate, at_commit, release) = record_gate();
            session.test_hold_next_push_commit(gate);
            let first = spawn_append(&ha, 3, "V");
            let held_at_commit = tokio::time::timeout(Duration::from_secs(10), at_commit)
                .await
                .is_ok();
            let second = spawn_append(&hb, 3, "U");
            tokio::time::sleep(Duration::from_millis(100)).await;
            let waiting = !second.is_finished();
            let _ = release.send(());
            let ended = tokio::time::timeout(Duration::from_secs(10), async {
                (first.await.unwrap().0, second.await.unwrap().0)
            })
            .await
            .expect("both pushes end");
            assert_eq!(
                (
                    held_at_commit,
                    waiting,
                    ended,
                    session.http_read_view().content,
                    loaded_copy(&fx).await
                ),
                (
                    true,
                    true,
                    ("Ok(())".to_string(), "Ok(())".to_string()),
                    "helloXYWV".to_string(),
                    json!("helloXYWV")
                ),
                "(the first push held before its commit, the second waiting then, both \
                 answers (the second's is push-stale), the text, a copy's text)"
            );
        }
        /// A push's record step whose outcome is not known leaves the slot
        /// with no recorded version: the store may hold the refused text and
        /// not the head. A close for good whose repair is not done then
        /// keeps the session as unrecorded, never closes it as recorded.
        #[tokio::test]
        async fn a_push_step_not_known_leaves_the_session_unrecorded_for_a_close() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                append(&ha, &fx, 0, "Y").await,
                "Ok(())",
                "fixture: recorded"
            );
            // A conflict writes no file, and its record is not the pair's,
            // so the next push takes the record step.
            let stat = fx.workspace.stat("a.md").unwrap();
            session.test_force_conflict("hello disk".to_string(), &stat);
            let (unknown, fired) = fail_stage(&fx, Stage::PublishEnd, RECORD);
            let refused = append(&ha, &fx, 1, "Z").await;
            drop(unknown);
            let slot = seen(&session);
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let failed = Arc::new(AtomicUsize::new(0));
            let failing = {
                let failed = Arc::clone(&failed);
                stages::observe(move |at, named, reached| {
                    if at == root.as_path() && named == RECORD && reached == Stage::PublishStart {
                        failed.fetch_add(1, Ordering::SeqCst);
                        return Err(std::io::Error::other("injected failure"));
                    }
                    Ok(())
                })
            };
            let closed = fx
                .registry
                .close_all("reset", Some(&fx.workspace), &fx.self_writes)
                .await;
            drop(failing);
            assert_eq!(
                (
                    refused,
                    fired.load(Ordering::SeqCst),
                    slot,
                    failed.load(Ordering::SeqCst) > 0,
                    closed.kept,
                    closed.unwritten
                ),
                (
                    "Err(NotRecorded)".to_string(),
                    1,
                    slot_line("unsettled", "none", None, true, false, false) + ", in flight",
                    true,
                    vec!["a.md".to_string()],
                    vec![]
                ),
                "(the push, the failures injected, the slot, the close's repair failed, \
                 the close kept, closed as recorded)"
            );
        }

        /// A journal a push creates replaces the void file whose removal its
        /// slot owed, which ends what is owed: a tick after it leaves the new
        /// journal at its name, and a copy serves the pushed text.
        #[tokio::test]
        async fn a_journal_a_push_creates_ends_the_owed_removal_of_the_void_one() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                append(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            assert_eq!(append(&ha, &fx, 1, "Y").await, "Ok(())", "fixture: a delta");
            let (failing, fired) = fail_stage(&fx, Stage::Unlink, JOURNAL);
            session.persist_recovery(&fx.workspace).await;
            drop(failing);
            let owed = seen(&session);
            let pushed = append(&ha, &fx, 2, "Z").await;
            let due = session.lock_state().recovery_pending;
            session.persist_pending_recovery(&fx.workspace).await;
            assert_eq!(
                (
                    fired.load(Ordering::SeqCst),
                    owed,
                    pushed,
                    due,
                    seen(&session),
                    journal_file(&fx, "a.md").exists(),
                    loaded_copy(&fx).await
                ),
                (
                    1,
                    slot_line("recorded", "none", Some(2), false, false, true),
                    "Ok(())".to_string(),
                    true,
                    slot_line("recorded", "own", Some(3), false, false, false),
                    true,
                    json!("helloXYZ")
                ),
                "(the removals failed, the slot after the rebase, the push, the tick due, \
                 the slot after the tick, the journal at its name, a copy's text)"
            );
        }

        /// A push lets go of its slot after its commit has let go of the state
        /// lock: where the slot's guard is released, the committed text is
        /// served and the slot is still held.
        #[tokio::test]
        async fn a_push_lets_go_of_the_slot_after_its_commit() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let noted = Arc::new(Mutex::new(Vec::new()));
            let (noting, probe) = (Arc::clone(&noted), Arc::clone(&session));
            session.test_on_next_push_release(move |path| {
                noting.lock().unwrap().push((
                    path.to_string(),
                    probe.http_read_view().content,
                    probe.record_slot.try_lock().is_err(),
                ));
            });
            let pushed = append(&ha, &fx, 0, "X").await;
            assert_eq!(
                (pushed, noted.lock().unwrap().clone()),
                (
                    "Ok(())".to_string(),
                    vec![("a.md".to_string(), "helloX".to_string(), true)]
                ),
                "(the push, what the release saw: the path, the text, the slot held)"
            );
        }

        /// A push's job asks its deadline between two updates of the batch's
        /// fold: a fold that passes it is refused `not-recorded` in time, and
        /// nothing is written.
        #[tokio::test]
        async fn a_fold_that_passes_the_deadline_is_refused_with_nothing_written() {
            let fx = fixture(&[("a.md", "hello")]);
            fx.registry
                .test_set_push_deadline(Duration::from_millis(500));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let asked = Arc::new(AtomicUsize::new(0));
            let counting = Arc::clone(&asked);
            session.test_between_push_updates(move || {
                counting.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(700));
            });
            let started = Instant::now();
            let pushed = ha
                .push(
                    Ok(&fx.workspace),
                    0,
                    None,
                    vec![
                        update("c1", json!([5, [0, "X"]])),
                        update("c1", json!([6, [0, "Y"]])),
                    ],
                )
                .await;
            let took = started.elapsed();
            // The job ends once its hook has returned.
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert_eq!(
                (
                    format!("{:?}", pushed.map(|_| ())),
                    took < Duration::from_secs(3),
                    asked.load(Ordering::SeqCst),
                    session.http_read_view().content,
                    seen(&session),
                    pair_on_disk(&fx, "a.md")
                ),
                (
                    "Err(NotRecorded)".to_string(),
                    true,
                    1,
                    "hello".to_string(),
                    slot_line("absent", "none", None, false, false, false),
                    (None, false)
                ),
                "(the push, in time, the hook asked, the text, the slot, the pair)"
            );
        }
    }

    // ---- a push's bounds, its refusals and what its step writes -----------

    mod push_bounds {
        use super::pair_load::{fail_stage, journal_file, StageHold};
        use super::record_slot::{pair_on_disk, seen, slot_line};
        use super::*;
        use chan_workspace::journal_frames;
        use chan_workspace::sidecar_store::stages::{self, Stage};
        use futures::FutureExt;

        const RECORD: &str = "v1/documents/a.md.json";
        const JOURNAL: &str = "v1/documents/a.md.journal";

        /// What a test notes of the store's stages, in order.
        type Reached = Arc<Mutex<Vec<(Stage, String)>>>;

        /// What `handle`'s push of `text` at the end of its session's text,
        /// at `base`, answers, as its Debug form without the position.
        async fn push_end(handle: &DocAttachHandle, fx: &Fixture, base: u64, text: &str) -> String {
            let end = handle
                .session()
                .http_read_view()
                .content
                .encode_utf16()
                .count();
            let pushed = handle
                .push(
                    Ok(&fx.workspace),
                    base,
                    None,
                    vec![update("c1", json!([end, [0, text]]))],
                )
                .await;
            format!("{:?}", pushed.map(|_| ()))
        }

        /// The frame types `rx` holds now, in order.
        fn kinds(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
            drain(rx)
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or("").to_string())
                .collect()
        }

        /// The text a load over a copy of `fx` taken now serves for `a.md`.
        async fn loaded_copy(fx: &Fixture) -> Value {
            let copy = crashed_copy(fx);
            served(&copy, "a.md").await.1
        }

        /// Note every stage `fx`'s store reaches until the guard drops, with
        /// the name it is reached by.
        fn reaches(fx: &Fixture) -> (stages::Observing, Reached) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let noted = Arc::new(Mutex::new(Vec::new()));
            let noting = Arc::clone(&noted);
            let observing = stages::observe(move |at, rel, stage| {
                if at == root.as_path() {
                    noting.lock().unwrap().push((stage, rel.to_string()));
                }
                Ok(())
            });
            (observing, noted)
        }

        /// How many of `noted`'s reaches are of `stage` named `rel`.
        fn count(noted: &Reached, stage: Stage, rel: &str) -> usize {
            noted
                .lock()
                .unwrap()
                .iter()
                .filter(|(at, named)| *at == stage && named == rel)
                .count()
        }

        /// Fail every reach of `stage` named `rel` in `fx`'s store, counting
        /// them.
        fn fail_every(
            fx: &Fixture,
            stage: Stage,
            rel: &'static str,
        ) -> (stages::Observing, Arc<AtomicUsize>) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let fired = Arc::new(AtomicUsize::new(0));
            let counting = Arc::clone(&fired);
            let observing = stages::observe(move |at, named, reached| {
                if at == root.as_path() && named == rel && reached == stage {
                    counting.fetch_add(1, Ordering::SeqCst);
                    return Err(std::io::Error::other("injected failure"));
                }
                Ok(())
            });
            (observing, fired)
        }

        /// A test's ends of a [`RecordGate`]: the step says it is there, then
        /// waits for its release.
        fn commit_gate() -> (
            RecordGate,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (entered, at_gate) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            (
                RecordGate {
                    entered,
                    release: released,
                },
                at_gate,
                release,
            )
        }

        /// A session of `a.md`, `hello`, whose first push took the record
        /// step, so that its next push creates the journal; the attachment's
        /// frames drained.
        async fn recorded_once(
            fx: &Fixture,
        ) -> (
            DocAttachHandle,
            mpsc::UnboundedReceiver<String>,
            Arc<DocSession>,
        ) {
            let (handle, mut frames) = attach(fx, "a.md", "w1", None).await;
            assert_eq!(
                push_end(&handle, fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            drain(&mut frames);
            let session = Arc::clone(handle.session());
            assert_eq!(
                seen(&session),
                slot_line("recorded", "none", Some(1), false, false, false),
                "fixture: the slot"
            );
            (handle, frames, session)
        }

        /// The id the first frame of the file at `path`'s journal name
        /// names, where a journal is there.
        fn journal_id_at(fx: &Fixture, path: &str) -> Option<String> {
            let bytes = std::fs::read(journal_file(fx, path)).ok()?;
            let walked = journal_frames::walk(&bytes);
            let first: Value = serde_json::from_slice(walked.payloads.first()?).ok()?;
            first["id"].as_str().map(str::to_string)
        }

        /// The bytes and the batches of the file at `path`'s journal name;
        /// none where there is no file.
        fn journal_size(fx: &Fixture, path: &str) -> (usize, usize) {
            let bytes = std::fs::read(journal_file(fx, path)).unwrap_or_default();
            let batches = journal_frames::walk(&bytes)
                .payloads
                .iter()
                .filter(|payload| {
                    serde_json::from_slice::<Value>(payload)
                        .is_ok_and(|frame| frame["k"] == "batch")
                })
                .count();
            (bytes.len(), batches)
        }

        /// A step's sync returns before the push's commit queues anything:
        /// at the end of a record's publication, at a journal's creation's
        /// two syncs and at an append's sync, read at the store's seam,
        /// neither the pusher's outbox nor a peer's holds a frame of that
        /// push.
        #[tokio::test]
        async fn a_steps_sync_returns_before_its_commit_queues_any_frame() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let (hb, _rxb) = attach(&fx, "a.md", "w2", None).await;
            let (pusher, peer) = (Arc::clone(&ha.queued), Arc::clone(&hb.queued));
            let before = (pusher.load(Ordering::SeqCst), peer.load(Ordering::SeqCst));
            let since = move |pusher: &AtomicU64, peer: &AtomicU64| {
                (
                    pusher.load(Ordering::SeqCst) - before.0,
                    peer.load(Ordering::SeqCst) - before.1,
                )
            };
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let noted = Arc::new(Mutex::new(Vec::new()));
            let observing = {
                let (noted, pusher, peer) =
                    (Arc::clone(&noted), Arc::clone(&pusher), Arc::clone(&peer));
                stages::observe(move |at, _, stage| {
                    if at == root.as_path()
                        && matches!(
                            stage,
                            Stage::PublishEnd
                                | Stage::FileSync
                                | Stage::DirSync
                                | Stage::AppendSync
                        )
                    {
                        noted.lock().unwrap().push((stage, since(&pusher, &peer)));
                    }
                    Ok(())
                })
            };
            let pushed = [
                push_end(&ha, &fx, 0, "X").await,
                push_end(&ha, &fx, 1, "Y").await,
                push_end(&ha, &fx, 2, "Z").await,
            ];
            drop(observing);
            let noted = noted.lock().unwrap().clone();
            assert_eq!(
                (pushed, noted, since(&pusher, &peer)),
                (
                    [
                        "Ok(())".to_string(),
                        "Ok(())".to_string(),
                        "Ok(())".to_string()
                    ],
                    vec![
                        (Stage::PublishEnd, (0, 0)),
                        (Stage::FileSync, (2, 1)),
                        (Stage::DirSync, (2, 1)),
                        (Stage::AppendSync, (4, 2)),
                    ],
                    (6, 3)
                ),
                "(the three pushes: a record step, a journal's creation, an append; at each \
                 sync the frames queued to the pusher and the peer since the first push; then \
                 after the three)"
            );
        }

        /// A next text whose record would not fit is refused `doc-too-large`
        /// before any I/O, the pair untouched. Over a file of more than
        /// 4 MiB the budget's worst case passes the record limit, so the text
        /// is counted: a run of control characters, shorter than the file,
        /// which a record holds at six bytes each.
        #[tokio::test]
        async fn a_next_text_whose_record_would_not_fit_is_refused_before_any_io() {
            let fx = fixture(&[]);
            // Ample for a debug build's work over these texts, so that only
            // the admission refuses.
            fx.registry.test_set_push_deadline(Duration::from_secs(60));
            let file = "a".repeat(4608 * 1024);
            std::fs::write(fx.root.path().join("a.md"), &file).unwrap();
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            // The budget is the file's size: the edit keeps the length.
            let recorded = ha
                .push(
                    Ok(&fx.workspace),
                    0,
                    None,
                    vec![update("c1", json!([file.len() - 1, [1, "!"]]))],
                )
                .await;
            assert!(recorded.is_ok(), "fixture: recorded: {recorded:?}");
            let control = "\u{1}".repeat(4352 * 1024);
            assert!(
                control.len() < file.len() && !recovery::admits_any_within(file.len() as u64),
                "fixture: shorter than the file, under a budget that is counted"
            );
            let pair = |fx: &Fixture| {
                pair_on_disk(fx, "a.md")
                    .0
                    .map(|(text, at, id)| (text.len(), at, id))
            };
            let before = pair(&fx);
            let (observing, noted) = reaches(&fx);
            let pushed = ha
                .push(
                    Ok(&fx.workspace),
                    1,
                    None,
                    vec![update("c1", json!([[file.len(), control]]))],
                )
                .await;
            drop(observing);
            assert!(
                matches!(
                    pushed,
                    Err(PushError::Apply(ApplyError::DocTooLarge { .. }))
                ),
                "the push is refused doc-too-large: {pushed:?}"
            );
            let view = ha.session().http_read_view();
            assert_eq!(
                (
                    noted.lock().unwrap().len(),
                    pair(&fx) == before,
                    view.authority_version,
                    view.content.len()
                ),
                (0, true, 1, file.len()),
                "(the store's stages the push reached, the pair untouched, the version, the \
                 text's length)"
            );
        }

        /// The journal's bounds hold at admission, with no tick: a burst of
        /// pushes, the flusher stopped, never grows the journal past 262144
        /// bytes or 512 batches, read from the file after each push. Small
        /// batches meet the batch bound first, large ones the byte bound; a
        /// copy taken after the burst serves every push.
        #[tokio::test]
        async fn a_burst_of_pushes_never_grows_the_journal_past_its_bounds() {
            let fx = fixture(&[("a.md", "")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let small = (0..520).map(|_| "x".to_string());
            let large = (0..60).map(|_| "y".repeat(6000));
            let (mut most, mut pushed, mut expected) = ((0, 0), Vec::new(), String::new());
            for (base, text) in small.chain(large).enumerate() {
                pushed.push(push_end(&ha, &fx, base as u64, &text).await);
                expected.push_str(&text);
                let (bytes, batches) = journal_size(&fx, "a.md");
                most = (most.0.max(bytes), most.1.max(batches));
            }
            let limit = journal_frames::FILE_LIMIT;
            assert_eq!(
                (
                    pushed.iter().all(|answer| answer == "Ok(())"),
                    most.1,
                    most.0 <= limit,
                    most.0 + 7000 > limit,
                    loaded_copy(&fx).await == json!(expected)
                ),
                (true, 512, true, true, true),
                "(every push landed, the most batches, the most bytes within the limit and \
                 within one large frame of it, a copy serves every push)"
            );
        }

        /// A changed budget takes the record step: the pair is no longer
        /// current for the head, so the batch is not appended to the journal
        /// and the record names the new budget.
        #[tokio::test]
        async fn a_changed_budget_takes_the_record_step() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            assert_eq!(
                push_end(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            assert_eq!(
                push_end(&ha, &fx, 1, "Y").await,
                "Ok(())",
                "fixture: a delta"
            );
            let budget = TEXT_WRITE_LIMIT + 1;
            ha.session().lock_state().write_budget = budget;
            let (observing, noted) = reaches(&fx);
            let pushed = push_end(&ha, &fx, 2, "Z").await;
            drop(observing);
            let record = match recovery::read(&fx.workspace, RecoveryKind::Document, "a.md") {
                Ok(recovery::Stored::Record(record)) => Some((
                    record.authority.content,
                    record.authority.version,
                    record.authority.write_budget,
                )),
                _ => None,
            };
            assert_eq!(
                (
                    pushed,
                    count(&noted, Stage::PublishStart, RECORD),
                    count(&noted, Stage::AppendWrite, JOURNAL),
                    record,
                    loaded_copy(&fx).await
                ),
                (
                    "Ok(())".to_string(),
                    1,
                    0,
                    Some(("helloXYZ".to_string(), 3, budget)),
                    json!("helloXYZ")
                ),
                "(the push, the record's publications, the journal's appends, the record's \
                 text, version and budget, a copy's text)"
            );
        }

        /// A push over a pair the head has left behind takes the record
        /// step: a commit made without the slot moved the head past what the
        /// pair replays to, so a batch appended to the journal would extend
        /// an older head; the record of the new head is written instead.
        #[tokio::test]
        async fn a_push_over_a_pair_left_behind_takes_the_record_step() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            assert_eq!(
                push_end(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: a record step"
            );
            assert_eq!(
                push_end(&ha, &fx, 1, "Y").await,
                "Ok(())",
                "fixture: a delta"
            );
            ha.session().apply_replace("$test", "helloXY!").unwrap();
            let base = ha.session().lock_state().version;
            let (observing, noted) = reaches(&fx);
            let pushed = push_end(&ha, &fx, base, "Z").await;
            drop(observing);
            assert_eq!(
                (
                    pushed,
                    count(&noted, Stage::PublishStart, RECORD),
                    count(&noted, Stage::AppendWrite, JOURNAL),
                    loaded_copy(&fx).await
                ),
                ("Ok(())".to_string(), 1, 0, json!("helloXY!Z")),
                "(the push, the record's publications, the journal's appends, a copy's text)"
            );
        }

        /// A move's mark set while a push's step is held in the store is
        /// answered `not-recorded`, never `moving`: the step's I/O began, so
        /// the store may hold the push. Nothing commits, and the slot is
        /// unsettled with the step in flight.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_move_set_while_a_step_is_held_is_answered_not_recorded() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            drain(&mut rxa);
            let session = Arc::clone(ha.session());
            let hold = StageHold::new(&fx, Stage::PublishStart, RECORD, RECORD);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move {
                    let pushed = push_end(&ha, &fx, 0, "X").await;
                    (ha, pushed)
                })
            };
            let entered = hold.entered();
            session.lock_state().move_mark = Some(SessionState::Clean);
            hold.release();
            let (_ha, pushed) = tokio::time::timeout(Duration::from_secs(10), pushing)
                .await
                .expect("the push ends once its step is let go")
                .unwrap();
            assert_eq!(
                (
                    entered,
                    pushed,
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    seen(&session)
                ),
                (
                    true,
                    "Err(NotRecorded)".to_string(),
                    "hello".to_string(),
                    vec![],
                    slot_line("unsettled", "none", None, false, false, false) + ", in flight"
                ),
                "(the step held, the push, the text, the pusher's frames, the slot)"
            );
        }

        /// With every blocking worker of its runtime held, a push is answered
        /// `not-recorded` by its deadline, and its job, queued behind them,
        /// does nothing when it finally starts: it does not fold the batch
        /// and reaches no stage of the store.
        #[test]
        fn a_push_is_answered_by_its_deadline_with_every_blocking_worker_held() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(1)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let fx = fixture(&[("a.md", "hello")]);
                fx.registry
                    .test_set_push_deadline(Duration::from_millis(300));
                let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
                drain(&mut rxa);
                let session = Arc::clone(ha.session());
                let asked = Arc::new(AtomicUsize::new(0));
                let counting = Arc::clone(&asked);
                session.test_between_push_updates(move || {
                    counting.fetch_add(1, Ordering::SeqCst);
                });
                let (holding, held) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let worker = tokio::task::spawn_blocking(move || {
                    let _ = holding.send(());
                    let _ = released.recv_timeout(Duration::from_secs(10));
                });
                held.await.expect("the pool's one worker is held");
                let batch = || {
                    vec![
                        update("c1", json!([5, [0, "X"]])),
                        update("c1", json!([6, [0, "Y"]])),
                    ]
                };
                let (observing, noted) = reaches(&fx);
                let started = Instant::now();
                let pushed = tokio::time::timeout(
                    Duration::from_secs(5),
                    ha.push(Ok(&fx.workspace), 0, None, batch()),
                )
                .await
                .map(|pushed| format!("{:?}", pushed.map(|_| ())));
                let took = started.elapsed();
                let _ = release.send(());
                worker.await.unwrap();
                // The pool's one worker takes its queue in order, so this runs
                // once the push's job has.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                let slot_free =
                    tokio::time::timeout(Duration::from_secs(5), session.record_slot.lock())
                        .await
                        .is_ok();
                drop(observing);
                assert_eq!(
                    (
                        pushed.ok(),
                        took < Duration::from_secs(2),
                        slot_free,
                        asked.load(Ordering::SeqCst),
                        noted.lock().unwrap().len(),
                        session.http_read_view().content,
                        kinds(&mut rxa),
                        seen(&session),
                        pair_on_disk(&fx, "a.md")
                    ),
                    (
                        Some("Err(NotRecorded)".to_string()),
                        true,
                        true,
                        0,
                        0,
                        "hello".to_string(),
                        vec![],
                        slot_line("absent", "none", None, false, false, false),
                        (None, false)
                    ),
                    "(the push, in time, the slot let go, the fold's questions asked, the \
                     store's stages reached, the text, the frames, the slot, the pair)"
                );
                // The hook and the observer are armed: the same push with the
                // pool free folds its two updates and reaches the store.
                fx.registry.test_set_push_deadline(Duration::from_secs(10));
                let (observing, noted) = reaches(&fx);
                let landed = ha.push(Ok(&fx.workspace), 0, None, batch()).await;
                drop(observing);
                assert_eq!(
                    (
                        format!("{:?}", landed.map(|_| ())),
                        asked.load(Ordering::SeqCst),
                        noted.lock().unwrap().is_empty()
                    ),
                    ("Ok(())".to_string(), 1, false),
                    "(the same push with the pool free, the fold's questions asked, no stage \
                     reached)"
                );
            });
            runtime.shutdown_timeout(Duration::from_secs(5));
        }

        /// A push's fold asks its deadline between two updates and stops at
        /// the first answer past it: a batch of three whose first question
        /// comes after the deadline is asked once, refused `not-recorded` in
        /// time, and nothing is written.
        #[tokio::test]
        async fn a_fold_past_its_deadline_stops_at_the_next_question() {
            let fx = fixture(&[("a.md", "hello")]);
            fx.registry
                .test_set_push_deadline(Duration::from_millis(600));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            drain(&mut rxa);
            let session = Arc::clone(ha.session());
            let asked = Arc::new(AtomicUsize::new(0));
            let counting = Arc::clone(&asked);
            session.test_between_push_updates(move || {
                if counting.fetch_add(1, Ordering::SeqCst) == 0 {
                    std::thread::sleep(Duration::from_millis(900));
                }
            });
            let (observing, noted) = reaches(&fx);
            let started = Instant::now();
            let pushed = ha
                .push(
                    Ok(&fx.workspace),
                    0,
                    None,
                    vec![
                        update("c1", json!([5, [0, "X"]])),
                        update("c1", json!([6, [0, "Y"]])),
                        update("c1", json!([7, [0, "Z"]])),
                    ],
                )
                .await;
            let took = started.elapsed();
            // The job holds the slot until it ends.
            let ended = tokio::time::timeout(Duration::from_secs(5), session.record_slot.lock())
                .await
                .is_ok();
            drop(observing);
            assert_eq!(
                (
                    format!("{:?}", pushed.map(|_| ())),
                    took < Duration::from_secs(2),
                    ended,
                    asked.load(Ordering::SeqCst),
                    noted.lock().unwrap().len(),
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    seen(&session),
                    pair_on_disk(&fx, "a.md")
                ),
                (
                    "Err(NotRecorded)".to_string(),
                    true,
                    true,
                    1,
                    0,
                    "hello".to_string(),
                    vec![],
                    slot_line("absent", "none", None, false, false, false),
                    (None, false)
                ),
                "(the push, in time, its job ended, the fold's questions asked, the store's \
                 stages reached, the text, the frames, the slot, the pair)"
            );
        }

        /// Just under 2 MiB of one-, two-, three- and four-byte characters.
        fn two_mib() -> String {
            "ab\u{e9}\u{6f22}\u{1f600}\n".repeat(TEXT_WRITE_LIMIT as usize / 12)
        }

        /// What `handle`'s push of `batch` at version 0 answers, and what its
        /// fold walked. The fold runs on the blocking pool and its counts are
        /// handed to the thread that awaited the push, so a test on a
        /// current-thread runtime reads them on its own thread around the
        /// push. The deadline is ample for any walk of a debug build, so the
        /// counts are handed back whatever the fold does.
        async fn walked(
            handle: &DocAttachHandle,
            fx: &Fixture,
            batch: Vec<UpdateJson>,
        ) -> (String, changes::WalkCounts) {
            fx.registry.test_set_push_deadline(Duration::from_secs(60));
            changes::take_walk_counts();
            let pushed = handle.push(Ok(&fx.workspace), 0, None, batch).await;
            (
                format!("{:?}", pushed.map(|_| ())),
                changes::take_walk_counts(),
            )
        }

        /// A push of 513 whole-document retains over a 2 MiB text folds
        /// without a walk: nothing is scanned, copied or allocated.
        #[tokio::test]
        async fn whole_document_retains_in_a_pushs_fold_walk_nothing() {
            let text = two_mib();
            let fx = fixture(&[("a.md", text.as_str())]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let len16 = changes::utf16_len(&text);
            let batch = (0..513).map(|_| update("c1", json!([len16]))).collect();
            let (pushed, counts) = walked(&ha, &fx, batch).await;
            assert_eq!(
                (pushed, counts, ha.session().lock_state().version),
                ("Ok(())".to_string(), changes::WalkCounts::default(), 513),
                "(the push, what its fold walked, the version)"
            );
        }

        /// The control of the walk counts a push's fold hands back, read as
        /// the whole retains' are: a batch of three retains split in two over
        /// the same text walks it three times, each a scan and a copy of the
        /// whole text into one new allocation.
        #[tokio::test]
        async fn split_retains_in_a_pushs_fold_are_counted_where_the_push_is_awaited() {
            let text = two_mib();
            let fx = fixture(&[("a.md", text.as_str())]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let len16 = changes::utf16_len(&text);
            let batch = (0..3)
                .map(|_| update("c1", json!([1, len16 - 1])))
                .collect();
            let (pushed, counts) = walked(&ha, &fx, batch).await;
            let bytes = text.len() as u64;
            assert_eq!(
                (pushed, counts),
                (
                    "Ok(())".to_string(),
                    changes::WalkCounts {
                        scanned: 3 * bytes,
                        copied: 3 * bytes,
                        allocations: 3
                    }
                ),
                "(the push, what its fold walked)"
            );
        }

        /// A step whose `Done` reaches the push before its deadline and is
        /// then held, before the commit's state lock, until after the
        /// deadline commits nothing: the push is refused `not-recorded`, no
        /// frame is queued, and the slot is unsettled with the step in
        /// flight.
        #[tokio::test]
        async fn a_done_held_past_the_deadline_before_its_commit_commits_nothing() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            fx.registry.test_set_push_deadline(Duration::from_secs(1));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
            drain(&mut rxa);
            drain(&mut rxb);
            let session = Arc::clone(ha.session());
            let (gate, at_commit, release) = commit_gate();
            session.test_hold_next_push_commit(gate);
            let started = Instant::now();
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { push_end(&ha, &fx, 0, "X").await })
            };
            let held = tokio::time::timeout(Duration::from_secs(5), at_commit)
                .await
                .is_ok();
            let in_time = started.elapsed() < Duration::from_secs(1);
            tokio::time::sleep_until((started + Duration::from_millis(1200)).into()).await;
            let _ = release.send(());
            let pushed = tokio::time::timeout(Duration::from_secs(5), pushing)
                .await
                .expect("the push ends once its commit is let go")
                .unwrap();
            assert_eq!(
                (
                    held,
                    in_time,
                    pushed,
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    kinds(&mut rxb),
                    seen(&session)
                ),
                (
                    true,
                    true,
                    "Err(NotRecorded)".to_string(),
                    "hello".to_string(),
                    vec![],
                    vec![],
                    slot_line("unsettled", "none", None, false, false, false) + ", in flight"
                ),
                "(the push held before its commit, its Done before the deadline, the push, \
                 the text, the pusher's and the peer's frames, the slot)"
            );
        }

        /// A journal's creation whose outcome is not known, then the record
        /// step `Done`: the push is applied, and the file at the journal's
        /// name names an id the new record does not, so nothing there loads;
        /// a copy serves the pushed text.
        #[tokio::test]
        async fn a_record_step_done_after_an_unknown_journal_creation_applies_the_push() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, mut rxa, session) = recorded_once(&fx).await;
            let (failing, fired) = fail_stage(&fx, Stage::FileSync, JOURNAL);
            let pushed = push_end(&ha, &fx, 1, "Y").await;
            drop(failing);
            let (record, at_name) = pair_on_disk(&fx, "a.md");
            let stray = journal_id_at(&fx, "a.md");
            let record_id = record.as_ref().and_then(|(_, _, id)| id.clone());
            assert_eq!(
                (
                    pushed,
                    fired.load(Ordering::SeqCst),
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    seen(&session),
                    record.map(|(text, at, _)| (text, at)),
                    at_name,
                    stray.is_some() && stray != record_id,
                    loaded_copy(&fx).await
                ),
                (
                    "Ok(())".to_string(),
                    1,
                    "helloXY".to_string(),
                    vec!["updates".to_string(), "push-ok".to_string()],
                    slot_line("recorded", "none", Some(2), false, false, true),
                    Some(("helloXY".to_string(), 2)),
                    true,
                    true,
                    json!("helloXY")
                ),
                "(the push, the failures injected, the text, the frames, the slot, the \
                 record, a file at the journal's name, it names another id, a copy's text)"
            );
        }

        /// A journal's creation whose outcome is not known, then the record
        /// step `NotDone`: the push is refused, and the slot is unsettled
        /// with the step in flight, since the file at the journal's name may
        /// hold the batch beside the live record's id.
        #[tokio::test]
        async fn a_record_step_not_done_after_an_unknown_journal_creation_unsettles_the_slot() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, mut rxa, session) = recorded_once(&fx).await;
            let (unknown, created) = fail_stage(&fx, Stage::FileSync, JOURNAL);
            let (refusing, published) = fail_stage(&fx, Stage::PublishStart, RECORD);
            let pushed = push_end(&ha, &fx, 1, "Y").await;
            drop((unknown, refusing));
            assert_eq!(
                (
                    pushed,
                    created.load(Ordering::SeqCst),
                    published.load(Ordering::SeqCst),
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    seen(&session),
                    pair_on_disk(&fx, "a.md").0.map(|(text, at, _)| (text, at))
                ),
                (
                    "Err(NotRecorded)".to_string(),
                    1,
                    1,
                    "helloX".to_string(),
                    vec![],
                    slot_line("unsettled", "none", None, true, false, true) + ", in flight",
                    Some(("helloX".to_string(), 1))
                ),
                "(the push, the failures injected at the creation and the publication, the \
                 text, the frames, the slot, the record)"
            );
        }

        /// A journal's creation and the record step both `NotDone`: the push
        /// is refused, and the slot is as it was but for the fault it notes;
        /// nothing is at the journal's name.
        #[tokio::test]
        async fn a_journal_creation_and_record_step_not_done_leave_the_slot_as_it_was() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, mut rxa, session) = recorded_once(&fx).await;
            let (refused, created) = fail_stage(&fx, Stage::Create, JOURNAL);
            let (refusing, published) = fail_stage(&fx, Stage::PublishStart, RECORD);
            let pushed = push_end(&ha, &fx, 1, "Y").await;
            drop((refused, refusing));
            assert_eq!(
                (
                    pushed,
                    created.load(Ordering::SeqCst),
                    published.load(Ordering::SeqCst),
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    seen(&session),
                    pair_on_disk(&fx, "a.md")
                ),
                (
                    "Err(NotRecorded)".to_string(),
                    1,
                    1,
                    "helloX".to_string(),
                    vec![],
                    slot_line("recorded", "none", Some(1), true, false, false),
                    (
                        Some((
                            "helloX".to_string(),
                            1,
                            pair_on_disk(&fx, "a.md").0.and_then(|(_, _, id)| id)
                        )),
                        false
                    )
                ),
                "(the push, the failures injected at the creation and the publication, the \
                 text, the frames, the slot, the pair)"
            );
        }

        /// Whether this process holds a file open at `path`, read from its
        /// descriptors' links.
        #[cfg(target_os = "linux")]
        fn open_here(path: &std::path::Path) -> bool {
            std::fs::read_dir("/proc/self/fd").is_ok_and(|fds| {
                fds.flatten()
                    .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == path))
            })
        }

        /// A journal's creation whose outcome is not known closes its file
        /// before the record step that follows writes anything: read at the
        /// store's seam, the file is open at the creation's sync and no
        /// longer at the publication's start.
        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn an_unknown_journal_creation_closes_its_file_before_the_record_step() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa, _session) = recorded_once(&fx).await;
            let journal = journal_file(&fx, "a.md");
            let journal = std::fs::canonicalize(journal.parent().unwrap())
                .unwrap()
                .join("a.md.journal");
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let noted = Arc::new(Mutex::new(Vec::new()));
            let observing = {
                let noted = Arc::clone(&noted);
                stages::observe(move |at, rel, stage| {
                    if at == root.as_path()
                        && ((stage == Stage::FileSync && rel == JOURNAL)
                            || (stage == Stage::PublishStart && rel == RECORD))
                    {
                        noted.lock().unwrap().push((stage, open_here(&journal)));
                    }
                    Ok(())
                })
            };
            let (failing, fired) = fail_stage(&fx, Stage::FileSync, JOURNAL);
            let pushed = push_end(&ha, &fx, 1, "Y").await;
            drop((failing, observing));
            let noted = noted.lock().unwrap().clone();
            assert_eq!(
                (pushed, fired.load(Ordering::SeqCst), noted),
                (
                    "Ok(())".to_string(),
                    1,
                    vec![(Stage::FileSync, true), (Stage::PublishStart, false)]
                ),
                "(the push, the failures injected, whether the journal is open at the \
                 creation's sync and at the publication's start)"
            );
        }

        /// With the slot held elsewhere, a push to a session that is frozen,
        /// closed, being moved, removed or another object is refused in one
        /// poll with that reason: it is refused before it waits for the slot.
        #[tokio::test]
        async fn a_push_the_session_refuses_is_answered_in_one_poll_with_the_slot_held() {
            let paths = [
                "frozen.md",
                "closed.md",
                "moving.md",
                "removed.md",
                "other.md",
            ];
            let fx = fixture(&paths.map(|path| (path, "hello")));
            let mut answers = Vec::new();
            for path in paths {
                let (handle, _frames) = attach(&fx, path, "w1", None).await;
                let session = Arc::clone(handle.session());
                let _slot = Arc::clone(&session.record_slot).lock_owned().await;
                let _freeze = (path == "frozen.md").then(|| fx.registry.freeze());
                match path {
                    "closed.md" => session.closed.store(true, Ordering::SeqCst),
                    "moving.md" => session.lock_state().move_mark = Some(SessionState::Clean),
                    "removed.md" => session.mark_removed(),
                    _ => {}
                }
                let epoch = (path == "other.md").then_some("another object");
                let answered = handle
                    .push(
                        Ok(&fx.workspace),
                        0,
                        epoch,
                        vec![update("c1", json!([5, [0, "X"]]))],
                    )
                    .now_or_never()
                    .map(|pushed| format!("{:?}", pushed.map(|_| ())));
                answers.push((path, answered, session.http_read_view().content));
            }
            let refused =
                |path, reason: &str| (path, Some(format!("Err({reason})")), "hello".to_string());
            assert_eq!(
                answers,
                vec![
                    refused("frozen.md", "Resetting"),
                    refused("closed.md", "Closed"),
                    refused("moving.md", "Moving"),
                    refused("removed.md", "Removed"),
                    refused("other.md", "WrongEpoch"),
                ],
                "(the session, the push's answer at its first poll, the text)"
            );
        }

        /// A workspace a reset or an import holds refuses a push as
        /// `resetting`, before any wait and with nothing written.
        #[tokio::test]
        async fn a_workspace_held_by_a_reset_refuses_a_push_as_resetting() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let (observing, noted) = reaches(&fx);
            let pushed = ha
                .push(
                    Err(StateAccessError::Busy),
                    0,
                    None,
                    vec![update("c1", json!([5, [0, "X"]]))],
                )
                .now_or_never()
                .map(|pushed| format!("{:?}", pushed.map(|_| ())));
            drop(observing);
            assert_eq!(
                (
                    pushed,
                    noted.lock().unwrap().len(),
                    ha.session().http_read_view().content
                ),
                (Some("Err(Resetting)".to_string()), 0, "hello".to_string()),
                "(the push at its first poll, the store's stages reached, the text)"
            );
        }

        /// No open workspace, or one being opened again, refuses a push as
        /// `not-recorded`, before any wait and with nothing written.
        #[tokio::test]
        async fn no_open_workspace_refuses_a_push_as_not_recorded() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let (observing, noted) = reaches(&fx);
            let mut answers = Vec::new();
            for access in [StateAccessError::Missing, StateAccessError::Reopening] {
                answers.push(
                    ha.push(
                        Err(access),
                        0,
                        None,
                        vec![update("c1", json!([5, [0, "X"]]))],
                    )
                    .now_or_never()
                    .map(|pushed| format!("{:?}", pushed.map(|_| ()))),
                );
            }
            drop(observing);
            assert_eq!(
                (
                    answers,
                    noted.lock().unwrap().len(),
                    ha.session().http_read_view().content,
                    seen(ha.session()),
                    pair_on_disk(&fx, "a.md")
                ),
                (
                    vec![Some("Err(NotRecorded)".to_string()); 2],
                    0,
                    "hello".to_string(),
                    slot_line("absent", "none", None, false, false, false),
                    (None, false)
                ),
                "(the pushes at their first poll with no workspace and one reopening, the \
                 store's stages reached, the text, the slot, the pair)"
            );
        }

        /// A freeze set while a push waits for an unsettled slot refuses it
        /// `resetting` once it has the slot and before the slot's repair
        /// writes anything: the store's seam sees no stage of the push.
        #[tokio::test]
        async fn a_freeze_set_while_a_push_waits_for_an_unsettled_slot_refuses_it_before_the_repair(
        ) {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                push_end(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: recorded"
            );
            session.test_mark_record_pending();
            let slot = Arc::clone(&session.record_slot).lock_owned().await;
            let (observing, noted) = reaches(&fx);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { push_end(&ha, &fx, 1, "Y").await })
            };
            tokio::time::sleep(Duration::from_millis(100)).await;
            let waiting = !pushing.is_finished();
            let freeze = fx.registry.freeze();
            drop(slot);
            let pushed = tokio::time::timeout(Duration::from_secs(10), pushing)
                .await
                .expect("the push ends once it has the slot")
                .unwrap();
            drop(observing);
            drop(freeze);
            assert_eq!(
                (
                    waiting,
                    pushed,
                    noted.lock().unwrap().clone(),
                    session.http_read_view().content,
                    seen(&session)
                ),
                (
                    true,
                    "Err(Resetting)".to_string(),
                    vec![],
                    "helloX".to_string(),
                    slot_line("unsettled", "none", Some(1), false, false, false)
                ),
                "(the push waiting for the slot, its answer, the store's stages reached, the \
                 text, the slot)"
            );
        }

        /// A freeze set while a push's repair of its slot is held in the
        /// store refuses the push `resetting` once the repair is done and
        /// before its own step writes anything: the store's seam sees the
        /// repair's publication and nothing after it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_freeze_set_during_the_repair_refuses_the_push_before_its_own_step() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                push_end(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: recorded"
            );
            session.test_mark_record_pending();
            let (observing, noted) = reaches(&fx);
            let hold = StageHold::new(&fx, Stage::PublishStart, RECORD, RECORD);
            let pushing = {
                let fx = Arc::clone(&fx);
                tokio::spawn(async move { push_end(&ha, &fx, 1, "Y").await })
            };
            let entered = hold.entered();
            let freeze = fx.registry.freeze();
            hold.release();
            let pushed = tokio::time::timeout(Duration::from_secs(10), pushing)
                .await
                .expect("the push ends once the repair is let go")
                .unwrap();
            drop(observing);
            drop(freeze);
            let writes = noted
                .lock()
                .unwrap()
                .iter()
                .filter(|(stage, _)| {
                    matches!(
                        stage,
                        Stage::PublishStart | Stage::Create | Stage::AppendWrite
                    )
                })
                .count();
            assert_eq!(
                (
                    entered,
                    pushed,
                    writes,
                    session.http_read_view().content,
                    pair_on_disk(&fx, "a.md").0.map(|(text, at, _)| (text, at))
                ),
                (
                    true,
                    "Err(Resetting)".to_string(),
                    1,
                    "helloX".to_string(),
                    Some(("helloX".to_string(), 1))
                ),
                "(the repair held, the push, the store's writes begun, the text, the record)"
            );
        }

        /// A push after the empty record's publication is `Done`, its removal
        /// failing so that the store keeps it, takes the record step and
        /// never a delta over the empty record, and a copy taken after its
        /// `push-ok` loads the pushed text.
        #[tokio::test]
        async fn a_push_over_the_empty_record_takes_the_record_step() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                push_end(&ha, &fx, 0, "X").await,
                "Ok(())",
                "fixture: recorded"
            );
            backdate_dirty(&session);
            let (failing, fired) = fail_every(&fx, Stage::Unlink, RECORD);
            assert!(
                flush_session(&session, &fx.workspace, &fx.self_writes).await,
                "fixture: the flush wrote the file"
            );
            session.persist_pending_recovery(&fx.workspace).await;
            drop(failing);
            // The flush's settlement, the record step after the flush and the
            // tick each fail a removal.
            assert_eq!(
                (fired.load(Ordering::SeqCst), seen(&session)),
                (3, slot_line("class none", "none", None, true, true, false)),
                "fixture: (the removals failed, the slot) once the empty record is published \
                 and its removal failed"
            );
            let (observing, noted) = reaches(&fx);
            let pushed = push_end(&ha, &fx, 1, "Y").await;
            drop(observing);
            assert_eq!(
                (
                    pushed,
                    count(&noted, Stage::PublishStart, RECORD),
                    count(&noted, Stage::Create, JOURNAL),
                    loaded_copy(&fx).await
                ),
                ("Ok(())".to_string(), 1, 0, json!("helloXY")),
                "(the push, the record's publications, the journal's creations, a copy's text)"
            );
        }
    }

    // ---- a whole-text write is recorded before it is applied ---------------

    mod whole_text_step {
        use super::pair_load::{fail_stage, StageHold};
        use super::record_slot::{pair_on_disk, seen, slot_line};
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};

        const RECORD: &str = "v1/documents/a.md.json";

        /// A write's answer as a test compares it.
        fn answer(written: Result<HttpReplaceOutcome, HttpWriteError>) -> String {
            match written {
                Ok(HttpReplaceOutcome::Applied { version }) => format!("applied at {version}"),
                Ok(HttpReplaceOutcome::Frozen) => "frozen".to_string(),
                Ok(HttpReplaceOutcome::Closed) => "closed".to_string(),
                Ok(HttpReplaceOutcome::Stale { .. }) => "stale".to_string(),
                Ok(_) => "another answer".to_string(),
                Err(error) => format!("{error:?}"),
            }
        }

        /// The preconditions of a write whose page read `base` from the
        /// session now: its version, its object and the base hash of `base`,
        /// no file token, arrived now.
        fn based_on(session: &DocSession, base: &str) -> WritePreconditions {
            let view = session.http_write_view();
            WritePreconditions {
                authority_version: Some(view.authority_version),
                authority_epoch: view.epoch,
                base_sha256: Some(chan_workspace::loaded_text_sha256(base)),
                arrived: Some(Instant::now()),
                ..WritePreconditions::default()
            }
        }

        /// What `handle`'s push of `text` at the end of its session's text,
        /// at `base`, answers, as its Debug form.
        async fn append(handle: &DocAttachHandle, fx: &Fixture, base: u64, text: &str) -> String {
            let end = handle
                .session()
                .http_read_view()
                .content
                .encode_utf16()
                .count();
            let pushed = handle
                .push(
                    Ok(&fx.workspace),
                    base,
                    None,
                    vec![update("c1", json!([end, [0, text]]))],
                )
                .await;
            format!("{:?}", pushed.map(|_| ()))
        }

        /// Whether `a.md` is marked in `fx`'s store.
        fn marked(fx: &Fixture) -> bool {
            recovery::marked(&fx.workspace, "a.md")
        }

        /// `session`'s write of `helloY` under `preconditions`, spawned with
        /// its record step held at the store's seam: the hold, and the task,
        /// which answers as [`answer`] does.
        fn write_held(
            fx: &Arc<Fixture>,
            session: &Arc<DocSession>,
            preconditions: WritePreconditions,
        ) -> (StageHold, tokio::task::JoinHandle<String>) {
            let hold = StageHold::new(fx, Stage::PublishStart, RECORD, RECORD);
            let writing = {
                let (fx, session) = (Arc::clone(fx), Arc::clone(session));
                tokio::spawn(
                    async move { answer(write(&fx, &session, "helloY", preconditions).await) },
                )
            };
            (hold, writing)
        }

        /// What the task of [`write_held`] answered, within the test's bound.
        async fn answered(writing: tokio::task::JoinHandle<String>) -> String {
            tokio::time::timeout(GATE_BOUND, writing)
                .await
                .expect("the write ends once its step is let go")
                .unwrap()
        }

        /// `wait`'s output, within the test's bound: a wait that does not end
        /// fails the test as `what`.
        async fn bounded<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(GATE_BOUND, wait)
                .await
                .unwrap_or_else(|_| panic!("{what} did not end within the test's bound"))
        }

        /// What hears each time a whole-text write of `session` is past its
        /// first judgment and its diff: the next thing it waits for is the
        /// record slot.
        fn past_its_diff(session: &DocSession) -> mpsc::UnboundedReceiver<()> {
            let (tx, rx) = mpsc::unbounded_channel();
            on_off_lock_diff(session, move |_| {
                let _ = tx.send(());
            });
            rx
        }

        /// Whether `rx` heard within the test's bound.
        async fn heard(rx: &mut mpsc::UnboundedReceiver<()>) -> bool {
            tokio::time::timeout(GATE_BOUND, rx.recv())
                .await
                .is_ok_and(|heard| heard.is_some())
        }

        /// The client of each update of each `batch` frame of `a.md`'s
        /// journal in `fx`'s store, frame by frame.
        fn journal_batches(fx: &Fixture) -> Vec<Vec<String>> {
            let bytes =
                std::fs::read(super::pair_load::journal_file(fx, "a.md")).unwrap_or_default();
            chan_workspace::journal_frames::walk(&bytes)
                .payloads
                .iter()
                .filter_map(|payload| serde_json::from_slice::<Value>(payload).ok())
                .filter(|frame| frame["k"] == "batch")
                .map(|frame| {
                    frame["updates"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|update| update["clientID"].as_str().unwrap_or("").to_string())
                        .collect()
                })
                .collect()
        }

        /// What a test notes of the store's stages, in order.
        type Reached = Arc<Mutex<Vec<(Stage, String)>>>;

        /// Note every stage `fx`'s store reaches until the guard drops.
        fn reached(fx: &Fixture) -> (stages::Observing, Reached) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let noted = Arc::new(Mutex::new(Vec::new()));
            let noting = Arc::clone(&noted);
            let observing = stages::observe(move |at, rel, stage| {
                if at == root.as_path() {
                    noting.lock().unwrap().push((stage, rel.to_string()));
                }
                Ok(())
            });
            (observing, noted)
        }

        /// The text of each draft of `fx`, by name.
        fn drafts(fx: &Fixture) -> Vec<(String, String)> {
            let Ok(names) = std::fs::read_dir(fx.workspace.drafts_dir()) else {
                return Vec::new();
            };
            let mut drafts: Vec<(String, String)> = names
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter_map(|name| {
                    let primary = fx.workspace.drafts_dir().join(&name).join("draft.md");
                    std::fs::read_to_string(primary)
                        .ok()
                        .map(|text| (name, text))
                })
                .collect();
            drafts.sort();
            drafts
        }

        /// The frame types `rx` holds now, in order.
        fn kinds(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
            drain(rx)
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or("").to_string())
                .collect()
        }

        /// The text a load over a copy of `fx` taken now serves for `a.md`.
        async fn loaded_copy(fx: &Fixture) -> Value {
            let copy = crashed_copy(fx);
            served(&copy, "a.md").await.1
        }

        /// What `session`'s whole-text write of `text` under `preconditions`
        /// answers, settled within the registry's deadline from now, as the
        /// route's is once it has read the body.
        async fn write(
            fx: &Fixture,
            session: &Arc<DocSession>,
            text: &str,
            preconditions: WritePreconditions,
        ) -> Result<HttpReplaceOutcome, HttpWriteError> {
            session
                .apply_http_replace(
                    &fx.workspace,
                    "$http",
                    text,
                    preconditions,
                    fx.registry.freezes(),
                    fx.registry.write_deadline(Instant::now()),
                )
                .await
        }

        /// While a whole-text write's step is held in the store nothing of
        /// the write is served: no update is queued to an attachment, and an
        /// attach, a pull and an HTTP read serve the text before it. Once the
        /// step lands the write commits, and a copy of the store loads it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_whole_text_write_is_recorded_before_its_fan_out() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            let (hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
            drain(&mut rxa);
            drain(&mut rxb);
            let session = Arc::clone(ha.session());
            let hold = StageHold::new(&fx, Stage::PublishStart, RECORD, RECORD);
            let writing = {
                let (fx, session) = (Arc::clone(&fx), Arc::clone(&session));
                tokio::spawn(async move {
                    let preconditions = current_preconditions(&session);
                    write(&fx, &session, "helloY", preconditions)
                        .await
                        .is_ok_and(|outcome| {
                            matches!(outcome, HttpReplaceOutcome::Applied { version: 1 })
                        })
                })
            };
            let entered = hold.entered();
            hb.pull(0, Some("another object"));
            let pulled = drain(&mut rxb);
            let (_hc, attached) = bounded("an attach", served(&fx, "a.md")).await;
            let while_held = (
                entered,
                kinds(&mut rxa),
                pulled
                    .iter()
                    .map(|frame| (frame["type"].clone(), frame["doc"].clone()))
                    .collect::<Vec<_>>(),
                attached,
                session.http_read_view().content,
            );
            hold.release();
            let applied = tokio::time::timeout(Duration::from_secs(10), writing)
                .await
                .expect("the write ends once its step is let go")
                .unwrap();
            assert_eq!(
                (
                    while_held,
                    applied,
                    kinds(&mut rxa),
                    kinds(&mut rxb),
                    session.http_read_view().content,
                    loaded_copy(&fx).await
                ),
                (
                    (
                        true,
                        vec![],
                        vec![(json!("snapshot"), json!("hello"))],
                        json!("hello"),
                        "hello".to_string()
                    ),
                    true,
                    vec!["updates".to_string()],
                    vec!["updates".to_string()],
                    "helloY".to_string(),
                    json!("helloY")
                ),
                "(while the step is held (it is held, the writer's page's frames, a pull, an \
                 attach, an HTTP read), applied at version 1, then both pages' frames, the \
                 HTTP read and a copy of the store)"
            );
        }

        /// A write of `helloY` that names its base hash, held in its step
        /// while a fresh attach is served `hello`, commits nothing once the
        /// step lands: the attach's fence refuses it at the commit, it is not
        /// recorded, the text stays `hello`, the slot is unsettled and the
        /// path is marked. A copy of the store taken while the step is held
        /// loads `hello`, and one taken once it landed, before the slot's
        /// repair, loads `helloY`: nothing else. The page's own push of `Y`
        /// then lands once.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_write_held_across_a_snapshot_attach_commits_nothing_and_the_pages_y_lands_once()
        {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            drain(&mut rxa);
            let session = Arc::clone(ha.session());
            let (hold, writing) = write_held(&fx, &session, based_on(&session, "hello"));
            let entered = hold.entered();
            let copy_held = loaded_copy(&fx).await;
            let (_hb, attached) = bounded("an attach", served(&fx, "a.md")).await;
            hold.release();
            let refused = (
                answered(writing).await,
                session.http_read_view().content,
                kinds(&mut rxa),
                seen(&session),
                marked(&fx),
            );
            let copy_landed = loaded_copy(&fx).await;
            let pushed = append(&ha, &fx, 0, "Y").await;
            assert_eq!(
                (
                    (entered, copy_held, attached),
                    refused,
                    copy_landed,
                    (
                        pushed,
                        session.http_read_view().content,
                        kinds(&mut rxa),
                        marked(&fx),
                        loaded_copy(&fx).await
                    )
                ),
                (
                    (true, json!("hello"), json!("hello")),
                    (
                        "Unrecorded".to_string(),
                        "hello".to_string(),
                        vec![],
                        slot_line("unsettled", "none", None, false, false, false) + ", in flight",
                        true
                    ),
                    json!("helloY"),
                    (
                        "Ok(())".to_string(),
                        "helloY".to_string(),
                        vec!["updates".to_string(), "push-ok".to_string()],
                        false,
                        json!("helloY")
                    )
                ),
                "((the step held, a copy then, the attach), (the write's answer, the text, the \
                 page's frames, the slot, marked), a copy once it landed, (the page's push, the \
                 text, its frames, marked, a copy))"
            );
        }

        /// The control: a fresh attach after a whole-text write committed is
        /// served the write's text.
        #[tokio::test]
        async fn an_attach_after_a_whole_text_writes_commit_is_served_its_text() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let written = answer(write(&fx, &session, "helloY", based_on(&session, "hello")).await);
            let (_hb, attached) = bounded("an attach", served(&fx, "a.md")).await;
            assert_eq!(
                (written, attached, marked(&fx), loaded_copy(&fx).await),
                (
                    "applied at 1".to_string(),
                    json!("helloY"),
                    false,
                    json!("helloY")
                ),
                "(the write's answer, the attach after it, marked, a copy)"
            );
        }

        /// A write that names the file token and no base hash, held in its
        /// step while the session's file time moves, commits nothing once the
        /// step lands: the commit's judgment refuses it, the text stays
        /// `hello` and the path is marked. The page's push of `Y` then lands
        /// once.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_write_held_while_the_file_time_moves_commits_nothing_and_the_pages_y_lands_once()
        {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            drain(&mut rxa);
            let session = Arc::clone(ha.session());
            let (hold, writing) = write_held(&fx, &session, current_preconditions(&session));
            let entered = hold.entered();
            let moved = {
                let mut st = session.lock_state();
                st.flushed_mtime_ns = st.flushed_mtime_ns.map(|ns| ns + 1);
                st.flushed_mtime_ns.is_some()
            };
            hold.release();
            let refused = (
                answered(writing).await,
                session.http_read_view().content,
                kinds(&mut rxa),
                marked(&fx),
            );
            let pushed = append(&ha, &fx, 0, "Y").await;
            assert_eq!(
                (
                    (entered, moved),
                    refused,
                    (pushed, session.http_read_view().content, marked(&fx))
                ),
                (
                    (true, true),
                    ("Unrecorded".to_string(), "hello".to_string(), vec![], true),
                    ("Ok(())".to_string(), "helloY".to_string(), false)
                ),
                "((the step held, the file time moved), (the write's answer, the text, the \
                 page's frames, marked), (the page's push, the text, marked))"
            );
        }

        /// A freeze set while a whole-text write waits for an unsettled slot
        /// (past its first judgment and its diff, the slot held by the test)
        /// refuses it as frozen before the slot's repair writes anything: the
        /// store's seam sees no stage, the text and the slot stay.
        #[tokio::test]
        async fn a_freeze_set_while_a_write_waits_for_an_unsettled_slot_refuses_it_before_the_repair(
        ) {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                answer(write(&fx, &session, "helloX", based_on(&session, "hello")).await),
                "applied at 1",
                "fixture: recorded"
            );
            session.test_mark_record_pending();
            let slot = bounded("the slot", Arc::clone(&session.record_slot).lock_owned()).await;
            let mut parked = past_its_diff(&session);
            let (observing, noted) = reached(&fx);
            let writing = {
                let (fx, session) = (Arc::clone(&fx), Arc::clone(&session));
                tokio::spawn(async move {
                    let preconditions = based_on(&session, "helloX");
                    answer(write(&fx, &session, "helloXY", preconditions).await)
                })
            };
            let waiting = heard(&mut parked).await && !writing.is_finished();
            let freeze = fx.registry.freeze();
            drop(slot);
            let written = answered(writing).await;
            drop(observing);
            drop(freeze);
            assert_eq!(
                (
                    waiting,
                    written,
                    noted.lock().unwrap().clone(),
                    session.http_read_view().content,
                    seen(&session)
                ),
                (
                    true,
                    "frozen".to_string(),
                    vec![],
                    "helloX".to_string(),
                    slot_line("unsettled", "none", Some(1), false, false, false)
                ),
                "(the write waiting for the slot, its answer, the store's stages reached, the \
                 text, the slot)"
            );
        }

        /// A whole-text write whose step is `Done` before its deadline and
        /// held past it before its commit commits nothing: it is not
        /// recorded, the text and both pages' frames are as before, the slot
        /// is unsettled with the step in flight, and the path is marked.
        #[tokio::test]
        async fn a_done_held_past_the_deadline_before_a_writes_commit_commits_nothing() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            fx.registry.test_set_push_deadline(Duration::from_secs(1));
            let (ha, mut rxa) = attach(&fx, "a.md", "w1", None).await;
            let (_hb, mut rxb) = attach(&fx, "a.md", "w2", None).await;
            drain(&mut rxa);
            drain(&mut rxb);
            let session = Arc::clone(ha.session());
            let (entered, at_commit) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            session.test_hold_next_push_commit(RecordGate {
                entered,
                release: released,
            });
            let started = Instant::now();
            let writing = {
                let (fx, session) = (Arc::clone(&fx), Arc::clone(&session));
                tokio::spawn(async move {
                    let preconditions = current_preconditions(&session);
                    answer(write(&fx, &session, "helloY", preconditions).await)
                })
            };
            let held = tokio::time::timeout(Duration::from_secs(5), at_commit)
                .await
                .is_ok();
            let in_time = started.elapsed() < Duration::from_secs(1);
            tokio::time::sleep_until((started + Duration::from_millis(1200)).into()).await;
            let _ = release.send(());
            let written = answered(writing).await;
            assert_eq!(
                (
                    held,
                    in_time,
                    written,
                    session.http_read_view().content,
                    kinds(&mut rxa),
                    kinds(&mut rxb),
                    seen(&session),
                    marked(&fx)
                ),
                (
                    true,
                    true,
                    "Unrecorded".to_string(),
                    "hello".to_string(),
                    vec![],
                    vec![],
                    slot_line("unsettled", "none", None, false, false, false) + ", in flight",
                    true
                ),
                "(the write held before its commit, its Done before the deadline, its answer, \
                 the text, both pages' frames, the slot, marked)"
            );
        }

        /// A whole-text write whose task is aborted while its step writes:
        /// the step lands with nobody to take it, the slot is left in flight
        /// and the path marked. Once the clean session is closed for good,
        /// its repair failing, a new registry of the same process does not
        /// serve the write's text: it is kept as a draft, the pair removed,
        /// the mark cleared, and the file's `hello` served.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_write_aborted_while_its_step_writes_is_not_served_by_a_later_session() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            let (hold, writing) = write_held(&fx, &session, current_preconditions(&session));
            let entered = hold.entered();
            writing.abort();
            let cancelled = writing.await.unwrap_err().is_cancelled();
            hold.release();
            drop(bounded("the slot", session.record_slot.lock()).await);
            let left = (seen(&session), marked(&fx));
            let (failing, failed) = fail_stage(&fx, Stage::Unlink, RECORD);
            let closed = bounded(
                "the close",
                fx.registry.close_all_at_shutdown(
                    Some(&fx.workspace),
                    &fx.self_writes,
                    StopKind::Close,
                ),
            )
            .await;
            drop(failing);
            let later = Arc::new(DocRegistry::new());
            let served_later = tokio::time::timeout(
                GATE_BOUND,
                later.attach(&fx.workspace, "a.md", "w-later", None),
            )
            .await
            .expect("the attach ends")
            .map(|mut handle| drain(&mut handle.take_frames()).remove(0)["doc"].clone())
            .map_err(|error| error.to_string());
            assert_eq!(
                (
                    (entered, cancelled, left),
                    (failed.load(Ordering::SeqCst), closed.lost),
                    (
                        served_later,
                        drafts(&fx),
                        pair_on_disk(&fx, "a.md"),
                        marked(&fx)
                    )
                ),
                (
                    (
                        true,
                        true,
                        (
                            slot_line("absent", "none", None, false, false, false) + ", in flight",
                            true
                        )
                    ),
                    (1, vec![]),
                    (
                        Ok(json!("hello")),
                        vec![("recovered-a.md".to_string(), "helloY".to_string())],
                        (None, false),
                        false
                    )
                ),
                "((the step held, the write cancelled, (the slot, marked) once the job let go), \
                 (the close's failed repairs, its losses), (what a later session serves, the \
                 drafts, the pair, marked))"
            );
        }

        /// A whole-text write that waits for an unsettled slot (past its first
        /// judgment and its diff, the slot held by the test) while the session
        /// is closed under the slot, as every close closes it, answers that
        /// the session closed, so the route judges it again by what holds the
        /// path now. The check right after the slot meets the close before
        /// the repair, which a closed session does not run: nothing is written
        /// and the slot stays as it was.
        #[tokio::test]
        async fn a_close_met_while_a_write_waits_for_an_unsettled_slot_answers_closed() {
            let fx = Arc::new(fixture(&[("a.md", "hello")]));
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            session.test_mark_record_pending();
            let slot = bounded("the slot", Arc::clone(&session.record_slot).lock_owned()).await;
            let mut parked = past_its_diff(&session);
            let (observing, noted) = reached(&fx);
            let writing = {
                let (fx, session) = (Arc::clone(&fx), Arc::clone(&session));
                tokio::spawn(async move {
                    let preconditions = based_on(&session, "hello");
                    answer(write(&fx, &session, "helloY", preconditions).await)
                })
            };
            let waiting = heard(&mut parked).await && !writing.is_finished();
            {
                let _st = session.lock_state();
                session.closed.store(true, Ordering::SeqCst);
            }
            drop(slot);
            let written = answered(writing).await;
            drop(observing);
            assert_eq!(
                (
                    waiting,
                    written,
                    noted.lock().unwrap().clone(),
                    session.http_read_view().content,
                    seen(&session)
                ),
                (
                    true,
                    "closed".to_string(),
                    vec![],
                    "hello".to_string(),
                    slot_line("unsettled", "none", None, false, false, false)
                ),
                "(the write waiting for the slot, its answer, the store's stages reached, the \
                 text, the slot)"
            );
        }

        /// A whole-text write over a pair that is current, its journal the
        /// slot's own (a push took the record step, the next created the
        /// journal), takes the delta step: one batch frame, its update the
        /// write's client's, is appended to that journal, and the record is
        /// left as it was. A copy of the workspace and the store loaded by a
        /// fresh registry replays the batch and serves the write's text.
        #[tokio::test]
        async fn a_whole_text_write_over_a_current_pair_appends_its_batch_to_the_journal() {
            let fx = fixture(&[("a.md", "hello")]);
            let (ha, _rxa) = attach(&fx, "a.md", "w1", None).await;
            let session = Arc::clone(ha.session());
            assert_eq!(
                (
                    append(&ha, &fx, 0, "X").await,
                    append(&ha, &fx, 1, "Y").await,
                    journal_batches(&fx).len()
                ),
                ("Ok(())".to_string(), "Ok(())".to_string(), 1),
                "fixture: a record step, then a journal created with its first batch"
            );
            let record_at = fx
                .workspace
                .paths()
                .editor_sessions
                .join("v1/documents/a.md.json");
            let record = std::fs::read(&record_at).unwrap();
            let written =
                answer(write(&fx, &session, "helloXYZ", based_on(&session, "helloXY")).await);
            let copy = crashed_copy(&fx);
            assert_eq!(
                (
                    written,
                    std::fs::read(&record_at).unwrap() == record,
                    journal_batches(&fx),
                    bounded("an attach of the copy", served(&copy, "a.md"))
                        .await
                        .1
                ),
                (
                    "applied at 3".to_string(),
                    true,
                    vec![vec!["c1".to_string()], vec!["$http".to_string()]],
                    json!("helloXYZ")
                ),
                "(the write's answer, the record unchanged, the journal's batches by client, \
                 what a copy serves)"
            );
        }
    }

    // ---- what a close and a removal's hold judge a session by -------------

    mod unrecorded {
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};

        /// Fail the reaches of `stage` named `rel` in `fx`'s record store,
        /// every one where `every` says so and else the first, counting them.
        fn failing(
            fx: &Fixture,
            stage: Stage,
            rel: &'static str,
            every: bool,
        ) -> (stages::Observing, Arc<AtomicUsize>) {
            let root = fx.workspace.editor_sessions().unwrap().root().to_path_buf();
            let fired = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&fired);
            let observing = stages::observe(move |at, named, reached| {
                if at == root.as_path()
                    && named == rel
                    && reached == stage
                    && (counted.fetch_add(1, Ordering::SeqCst) == 0 || every)
                {
                    return Err(std::io::Error::other("injected failure"));
                }
                Ok(())
            });
            (observing, fired)
        }

        /// What the store holds of a session's unwritten text, one row each.
        #[derive(Clone, Copy, Debug)]
        enum Row {
            /// Recorded and settled at the head.
            SettledAtHead,
            /// Unsettled by a rebase that was not `Done`, over a pair that
            /// held the head.
            RebaseNotDoneOverTheHead,
            /// Absent.
            Absent,
            /// Behind the head.
            BehindTheHead,
            /// Unsettled by an `Unknown` invalidation, the session unwritten
            /// again since.
            UnwrittenAgainAfterAnUnknownInvalidation,
        }

        const RECORD: &str = "v1/documents/a.md.json";

        /// A session of `a.md` (`hello` on disk) in `fx` left as `row`
        /// says, in a conflict so that no flush writes its text, with its
        /// frames, and the failure that keeps the record steps of the close
        /// or the hold that follows from being `Done`.
        async fn row_fixture(
            fx: &Fixture,
            row: Row,
        ) -> (
            DocAttachHandle,
            mpsc::UnboundedReceiver<String>,
            Option<(stages::Observing, Arc<AtomicUsize>)>,
        ) {
            let (handle, frames) = attach(fx, "a.md", "w1", None).await;
            let session = Arc::clone(handle.session());
            session.apply_replace("c1", "helloY").unwrap();
            let conflict = || {
                let stat = fx.workspace.stat("a.md").unwrap();
                session.test_force_conflict("hello disk".to_string(), &stat);
            };
            let failure = match row {
                Row::SettledAtHead => {
                    conflict();
                    session.persist_pending_recovery(&fx.workspace).await;
                    None
                }
                Row::RebaseNotDoneOverTheHead => {
                    conflict();
                    session.persist_pending_recovery(&fx.workspace).await;
                    Some(failing(fx, Stage::PublishEnd, RECORD, true))
                }
                Row::Absent => {
                    conflict();
                    Some(failing(fx, Stage::PublishStart, RECORD, true))
                }
                Row::BehindTheHead => {
                    conflict();
                    session.persist_pending_recovery(&fx.workspace).await;
                    session.apply_replace("$test", "helloYZ").unwrap();
                    Some(failing(fx, Stage::PublishStart, RECORD, true))
                }
                Row::UnwrittenAgainAfterAnUnknownInvalidation => {
                    session.persist_pending_recovery(&fx.workspace).await;
                    assert!(
                        flush_session(&session, &fx.workspace, &fx.self_writes).await,
                        "fixture: the flush wrote the file"
                    );
                    let (once, fired) = failing(fx, Stage::UnlinkDirSync, "v1/documents", false);
                    let _ = session.persist_record(&fx.workspace).await;
                    drop(once);
                    assert_eq!(fired.load(Ordering::SeqCst), 1, "fixture: the hook fired");
                    // A conflict at the same version: unwritten again.
                    let version = session.lock_state().version;
                    conflict();
                    assert_eq!(
                        session.lock_state().version,
                        version,
                        "fixture: same version"
                    );
                    Some(failing(fx, Stage::PublishStart, RECORD, true))
                }
            };
            let st = session.lock_state();
            assert!(st.session_state.is_dirty(), "fixture: {row:?}: unwritten");
            drop(st);
            (handle, frames, failure)
        }

        /// Each row of what a session's unwritten text counts as is judged
        /// alike by a close, which keeps an unrecorded session and closes
        /// a recorded one, and by a removal's hold, which names an
        /// unrecorded one: recorded where the store holds the head, in the
        /// form a rebase not `Done` left or the one before; unrecorded
        /// where it holds nothing, an older head, or nothing known since an
        /// invalidation.
        #[tokio::test]
        async fn a_close_and_a_removals_hold_judge_unwritten_text_alike() {
            for (row, unrecorded) in [
                (Row::SettledAtHead, false),
                (Row::RebaseNotDoneOverTheHead, false),
                (Row::Absent, true),
                (Row::BehindTheHead, true),
                (Row::UnwrittenAgainAfterAnUnknownInvalidation, true),
            ] {
                let mut judged = Vec::new();
                for by_close in [true, false] {
                    let fx = fixture(&[("a.md", "hello")]);
                    let (handle, _frames, failure) = row_fixture(&fx, row).await;
                    let named = if by_close {
                        let closed = fx
                            .registry
                            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
                            .await;
                        match (closed.kept.as_slice(), closed.unwritten.as_slice()) {
                            ([kept], []) if kept == "a.md" => true,
                            ([], [unwritten]) if unwritten == "a.md" => false,
                            other => panic!("{row:?}: the close answered {other:?}"),
                        }
                    } else {
                        let named = fx
                            .registry
                            .flush_and_record_all(Some(&fx.workspace), &fx.self_writes)
                            .await;
                        named == vec!["a.md".to_string()]
                    };
                    if let Some((failing, fired)) = failure {
                        drop(failing);
                        assert!(fired.load(Ordering::SeqCst) > 0, "{row:?}: the hook fired");
                    }
                    drop(handle);
                    judged.push(named);
                }
                assert_eq!(
                    judged,
                    vec![unrecorded, unrecorded],
                    "{row:?}: unrecorded as (a close, a removal's hold) judge it"
                );
            }
        }

        /// The three ends of a close over a session whose unwritten text is
        /// unrecorded: a close that keeps (`Keep`) keeps it open with its
        /// page; a close for good and an exit let it go as lost and tell its
        /// page so, and only the close for good says `closed`.
        #[tokio::test]
        async fn the_three_ends_of_a_close_over_unwritten_unrecorded_text() {
            for end in [CloseEnd::Keep, CloseEnd::ForGood, CloseEnd::Exit] {
                let fx = fixture(&[("a.md", "hello")]);
                let (handle, mut frames, failure) = row_fixture(&fx, Row::Absent).await;
                drain(&mut frames);
                let closed = match end {
                    CloseEnd::Keep => {
                        fx.registry
                            .close_all("reset", Some(&fx.workspace), &fx.self_writes)
                            .await
                    }
                    CloseEnd::ForGood => {
                        fx.registry
                            .close_all_at_shutdown(
                                Some(&fx.workspace),
                                &fx.self_writes,
                                StopKind::Close,
                            )
                            .await
                    }
                    CloseEnd::Exit => {
                        fx.registry
                            .close_all_at_shutdown(
                                Some(&fx.workspace),
                                &fx.self_writes,
                                StopKind::Exit,
                            )
                            .await
                    }
                };
                drop(failure);
                let seen = drain(&mut frames);
                let told: Vec<String> = seen
                    .iter()
                    .filter_map(|frame| frame["error"].as_str().map(str::to_string))
                    .collect();
                let said_closed = seen.iter().any(|frame| frame["type"] == "closed");
                let open = fx.registry.get("a.md").is_some();
                let expected = match end {
                    CloseEnd::Keep => (vec!["a.md".to_string()], Vec::new(), None, false, true),
                    CloseEnd::ForGood => (
                        Vec::new(),
                        vec!["a.md".to_string()],
                        Some(LOST_UNWRITTEN_ERROR),
                        true,
                        false,
                    ),
                    CloseEnd::Exit => (
                        Vec::new(),
                        vec!["a.md".to_string()],
                        Some(LOST_AT_EXIT_ERROR),
                        false,
                        false,
                    ),
                };
                let loss_told = expected
                    .2
                    .filter(|error| told.iter().any(|told| told == error));
                assert_eq!(
                    (closed.kept, closed.lost, loss_told, said_closed, open),
                    expected,
                    "{end:?}: (kept, lost, the loss told, `closed` said, still open); told {told:?}"
                );
                drop(handle);
            }
        }
    }
}

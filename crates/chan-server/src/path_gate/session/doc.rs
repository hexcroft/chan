//! Live co-editing document sessions: the `/api/doc/ws` WebSocket route and
//! its HTTP twin, `POST /api/doc/sync`.
//!
//! One duplex socket per (editor mount, document) attachment, modeled on
//! the terminal route rather than the tenant-wide `/ws` broadcast: doc
//! traffic is keystroke-scale and per-path, and a lost or reordered frame
//! permanently desyncs a peer, so every attachment gets its own lossless
//! per-socket FIFO. chan-server is the central authority in the
//! `@codemirror/collab` update-log model: clients push `{version,
//! updates}`, the authority accepts a push only at a matching version
//! (a stale push rebases client-side and retries), and never transforms.
//!
//! Every accepted upgrade opens with a `hello` frame, sent before the
//! session is attached. The snapshot or the catch-up follows it, or the
//! `error` frame of a dial this route refuses.
//!
//! A version counts updates within a document lineage. Every versioned
//! frame carries that lineage's opaque `epoch`, which can survive reaping
//! and restart. A resume without both fields gets a snapshot. A named
//! client also proves the text of its base and numbers its edits so it can
//! settle an unanswered push. Unnamed clients may still omit the epoch on
//! a push.
//!
//! A page that cannot hold a socket runs one exchange of it over
//! `POST /api/doc/sync`: one named attach, at most one push and, when
//! asked, a flush, answered with the frames the socket would have sent, in
//! its order, with no close.
//!
//! The frame enums below ARE the wire contract the SPA's docSync layer
//! builds against; the serde tests in this module pin every tag, field
//! name, and shape. Change a pin only together with the client.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::{CloseFrame, Message};
#[cfg(test)]
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{Sink, SinkExt, Stream};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

use crate::error::{err, err_state};
#[cfg(test)]
use crate::extract::Query;
use crate::path_gate::doc_sessions::changes::{ApplyError, ChangeSetJson};
use crate::path_gate::doc_sessions::{
    AttachError, AttachRequest, DocAttachHandle, Ended, OutItem, PushError, RefusedPush, Resume,
};
use crate::path_gate::op::{Admit, Admitted, DocSocket, DocSync};
#[cfg(test)]
use crate::path_gate::Row;
use crate::path_gate::TenantWorkspace;
use crate::routes::files::FileRoot;
use crate::signal::now_unix_secs;
use crate::state::{AppState, StateAccessError};

/// Query parameters for `GET /api/doc/ws`.
#[derive(Debug, Deserialize)]
pub struct DocQuery {
    h: Option<String>,
    /// Workspace-relative POSIX path of the document to attach.
    path: String,
    /// The window labels this cursor. Two panes of one window can attach
    /// the same document with distinct client ids.
    w: String,
    /// A named attachment can settle its numbered edits on reconnect.
    client: Option<String>,
    /// A complete named base includes the hash of the synced UTF-8 text.
    base_sha256: Option<String>,
    /// Request a snapshot even when the log covers the base.
    snapshot: Option<String>,
    /// The confirmed version in the lineage named by `epoch`.
    version: Option<u64>,
    epoch: Option<String>,
    /// Even an unknown root must hear the permanent refusal after hello.
    root: Option<String>,
    /// A draft's lifetime id. Carrying one names the draft root.
    #[serde(default)]
    draft_id: Option<String>,
}

/// Whether a tag names a file root other than the workspace's: a root that
/// is not `workspace`, or a draft's id with or without a root. The session
/// registries are keyed by a bare path and a draft's path can spell a user
/// file's, so a caller that names another root is refused before a registry
/// is asked for the path.
pub(crate) fn names_another_root(root: Option<FileRoot>, draft_id: Option<&str>) -> bool {
    draft_id.is_some() || !matches!(root, None | Some(FileRoot::Workspace))
}

/// The sentence of the error frame a dial hears when it names another file
/// root.
const WORKSPACE_FILES_ONLY: &str = "document sessions serve workspace files only: \
     a draft is read and written through /api/fs with root=draft";

/// CodeMirror's update with an optional document sequence number. Leave
/// the number untyped until the attachment is known. A named peer gets
/// `bad-seq` for an invalid value and an unnamed peer can send any value.
/// The change grammar is structural on both paths. Effects are ignored.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct WireUpdate {
    #[serde(rename = "clientID")]
    pub(crate) client_id: String,
    pub(crate) changes: ChangeSetJson,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) seq: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    /// Submit local updates on top of `version` (the client's confirmed
    /// version). Accepted only when it matches the authority's current
    /// version. Only one push is in flight per attachment. A malformed
    /// `changes` rejects the entire frame before the session sees it.
    #[serde(rename = "push")]
    Push {
        version: u64,
        #[serde(default)]
        epoch: Option<String>,
        updates: Vec<WireUpdate>,
    },
    /// An explicit pull from another lineage is answered with a snapshot.
    #[serde(rename = "pull")]
    Pull {
        version: u64,
        #[serde(default)]
        epoch: Option<String>,
    },
    /// Local selection moved. UTF-16 doc offsets, client-throttled; the
    /// server clamps, stamps the current version, and fans to the other
    /// attachments without rebasing.
    #[serde(rename = "cursor")]
    Cursor { anchor: u64, head: u64 },
}

/// A peer cursor as other attachments see it. `id` is the server attach
/// id, NOT the window id (two panes of one window may attach the same
/// doc); `w` is the owning window, resolved to a display name through the
/// session roster; `version` is the doc version the offsets were stamped
/// against.
#[derive(Debug, Serialize)]
pub(crate) struct PeerCursor {
    pub(crate) id: u64,
    pub(crate) w: String,
    pub(crate) anchor: u64,
    pub(crate) head: u64,
    pub(crate) version: u64,
}

/// The word a document socket's `hello` names in its `caps`: an edit pushed
/// on the socket is echoed to it and to every other attachment, and its
/// `push-ok` sent, only after the edit's record step is durable in the
/// editor-session store. A page may therefore let go of its own copy of an
/// edit once the edit is acknowledged: a process that ends after the
/// acknowledgement leaves a record that replays to the edit.
const DURABLE_ACK: &str = "durable-ack";

/// The word a `hello` names for numbered pushes settled by receipt: a named
/// attach on a later socket hears what landed of the edits its client pushed
/// before, its own entries on a resume and its last number as a snapshot's
/// `landed`, and `POST /api/doc/sync` runs one exchange of the socket for a
/// page that cannot hold one.
const LINEAGE: &str = "lineage";

/// What every document `hello` names, a socket's and a sync answer's, in
/// this order.
pub(crate) const CAPS: &[&str] = &[DURABLE_ACK, LINEAGE];

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ServerFrame {
    #[serde(rename = "moved")]
    Moved {
        from: String,
        to: String,
        epoch: String,
        intent_id: String,
        done: bool,
    },
    /// The first message of every accepted upgrade, sent before the
    /// session is attached. The page counts any frame it can parse as its
    /// socket's first and stops its attach timer there, so a snapshot that
    /// takes long to build or to send is not read as a dial that failed.
    ///
    /// `caps` names what the server promises of this socket: [`DURABLE_ACK`]
    /// and [`LINEAGE`] ([`CAPS`]). A page that does not know the field reads
    /// `type` and ignores it. A page that knows it takes a `hello` with no
    /// `caps`, or without a word it relies on, as one from a server that
    /// makes no such promise: an older server's socket and a drawing's send
    /// such a `hello`.
    #[serde(rename = "hello")]
    Hello { caps: &'static [&'static str] },
    /// Full document state: answers an attach without a usable
    /// `?version=`, and any hard resync. `mtime_ns` is the
    /// flushed-to-disk CAS token as a decimal string (the `/api/fs`
    /// convention: nanosecond epoch timestamps overflow JS number
    /// precision), null when the disk state is unknown. `size` is the
    /// saved file size paired with that token, omitted when unknown.
    /// `conflicted` mirrors the retained disk-conflict state so a fresh attach can
    /// surface the resolve UI immediately. Every versioned answer names
    /// the lineage that issued its version.
    #[serde(rename = "snapshot")]
    Snapshot {
        path: String,
        version: u64,
        epoch: String,
        doc: String,
        dirty: bool,
        conflicted: bool,
        /// While `conflicted`, the disk side of the conflict the session
        /// holds: the file's time as a decimal string, or null where that
        /// side is a gone file. Absent otherwise. As a read's field of the
        /// same name; an overwrite names it back as `disk_mtime_ns`.
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_mtime_ns: Option<Option<String>>,
        /// While `conflicted`, the name of that disk side: an opaque string
        /// that moves whenever the side's bytes or its time do. Absent
        /// otherwise. As a read's field of the same name; an overwrite names
        /// it back as `disk_side`.
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_side: Option<String>,
        mtime_ns: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        cursors: Vec<PeerCursor>,
        /// A named attach alone gets the cause of the reset and the
        /// client's last recorded sequence number, or "unknown".
        #[serde(skip_serializing_if = "Option::is_none")]
        reset: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        landed: Option<serde_json::Value>,
    },
    /// Committed updates, broadcast to every attachment INCLUDING the
    /// sender: the own-clientID echo is the sender's confirmation
    /// (standard `@codemirror/collab` pattern). `version` is the base the
    /// first update applies to; each socket sees strictly increasing,
    /// gapless versions. An incremental resume opens with one of these
    /// frames even when the client is current and the array is empty.
    #[serde(rename = "updates")]
    Updates {
        version: u64,
        epoch: String,
        updates: Vec<WireUpdate>,
    },
    /// The in-flight push committed; `version` is the authority version
    /// after the commit.
    #[serde(rename = "push-ok")]
    PushOk { version: u64, epoch: String },
    /// The in-flight push's base version did not match; `version` is the
    /// authority's current version. The missed `updates` frames are
    /// already in flight on this same socket: rebase through them and
    /// re-push.
    #[serde(rename = "push-stale")]
    PushStale { version: u64, epoch: String },
    /// The named push could not be recorded. Keep the socket open and
    /// the edits pending for retry.
    #[serde(rename = "push-failed")]
    PushFailed {
        version: u64,
        epoch: String,
        message: String,
    },
    /// A peer's cursor moved. Same fields as a `snapshot.cursors` entry.
    #[serde(rename = "cursor")]
    Cursor {
        id: u64,
        w: String,
        anchor: u64,
        head: u64,
        version: u64,
    },
    /// A peer detached; drop its cursor.
    #[serde(rename = "cursor-gone")]
    CursorGone { id: u64 },
    /// The authority flushed to disk (`dirty: false` plus the fresh
    /// `mtime_ns` token and saved file `size`) or repeatedly failed to
    /// (an `error` message; the session stays live and the content is safe
    /// in memory and in every client). Clients stamp `savedMtimeNs` from
    /// `mtime_ns`: that token keeps the classic autosave CAS correct after
    /// a degradation.
    #[serde(rename = "flush")]
    Flush {
        dirty: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        mtime_ns: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The session entered (`active: true`) or left (`active: false`)
    /// retained disk-conflict state: an external disk write and live
    /// edits diverged irreconcilably, the authority paused flushing,
    /// and both sides are held for explicit resolution through
    /// `/api/session-conflicts/resolve`. A retained-side refresh (the
    /// disk moved again mid-conflict, its bytes or its time alone)
    /// re-announces with `active: true`. `disk_mtime_ns` is the retained
    /// disk token, same encoding as `mtime_ns` elsewhere: the time an
    /// overwrite names. `disk_side`, on an `active: true` frame alone, is
    /// the retained side's name, which an overwrite names back: an opaque
    /// string that moves whenever the side's bytes or its time do, so it
    /// tells apart two sides at one time.
    #[serde(rename = "conflict")]
    Conflict {
        active: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_mtime_ns: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_side: Option<String>,
    },
    /// The file vanished on disk. The client routes into its
    /// missing-file machinery; the server keeps the session but stops
    /// flushing and takes no push until a file is back at the path (a
    /// deliberate delete is never resurrected).
    #[serde(rename = "removed")]
    Removed,
    /// Protocol error (malformed frame, bad changeset, oversized doc, a
    /// push that names another session object, a push into a session whose
    /// file is gone or that a move of its file holds), followed by the server
    /// closing this attachment: a garbled frame means a desynced peer, so
    /// this route errors loudly, unlike `/ws`'s silent drop. A push the
    /// session refuses with one of these is applied in no part.
    #[serde(rename = "error")]
    Error {
        message: String,
        reason: &'static str,
    },
    /// Registry-initiated teardown (storage reset, shutdown).
    #[serde(rename = "closed")]
    Closed { reason: &'static str },
}

impl TenantWorkspace {
    /// Upgrade a dial of `GET /api/doc/ws` to a document's socket, on the
    /// dial's query and the upgrade its admit binds. The workspace is looked
    /// for here, before the upgrade, and the socket's task takes what the
    /// look answered with the query and the state: a dial that finds the
    /// workspace held, missing or being reopened still upgrades, and hears
    /// its `hello` and then the error frame that says so.
    ///
    /// The socket's attach is admitted in the generation the admit was minted
    /// in, and its pushes are accepted only while the gate is open in it: a
    /// dial minted before a reset or an import began another hears
    /// `path-busy` at its attach, and a socket attached before one hears
    /// `resetting` at its next push.
    ///
    /// An admit that is not this tenant's own for this operation is refused
    /// before the upgrade, with no socket opened.
    pub(crate) fn op_doc_socket(&self, state: &Arc<AppState>, admit: Admit<DocSocket>) -> Response {
        let ((query, ws), expected) = match admit.verify_on(self, state) {
            Ok(Admitted {
                input, expected, ..
            }) => (input, expected),
            Err(refused) => return refused.into_response(),
        };
        // The socket's task outlives this call's borrow of the state.
        let state = Arc::clone(state);
        // A missing workspace (e.g. a dial racing a storage reset's cell
        // swap) still upgrades and answers an error FRAME before closing,
        // symmetric with attach failures: the frame's reason tells the page
        // that a redial can succeed.
        let workspace = self.snapshot().map(|(workspace, _)| workspace);
        let clients = state.client_sessions.clone();
        let holder = query.h.clone();
        let window = query.w.clone();
        // The upgrade resumes on a different task, after the request ends.
        #[cfg(test)]
        let dial = crate::path_gate::witness::origin();
        ws.on_upgrade(move |socket| {
            crate::client_connections::serve(
                socket,
                clients,
                holder,
                window,
                "document",
                move |socket, client| async move {
                    let _client = client;
                    let upgraded = upgraded_ws(socket, state, workspace, query, expected);
                    #[cfg(test)]
                    let upgraded = crate::path_gate::detector::fresh(dial, upgraded);
                    upgraded.await;
                },
            )
        })
        .into_response()
    }
}

/// The handler of `GET /api/doc/ws` as a test mounts it on a bare route: the
/// route's own handler over a row minted for the test.
#[cfg(test)]
pub(crate) async fn api_doc_ws(
    State(state): State<Arc<AppState>>,
    query: Query<DocQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    crate::routes::api_doc_ws(Row::test_minted(&state), State(state), query, ws).await
}

async fn upgraded_ws<S>(
    mut socket: S,
    state: Arc<AppState>,
    workspace: Result<Arc<chan_workspace::Workspace>, StateAccessError>,
    query: DocQuery,
    expected: u64,
) where
    S: Sink<Message, Error = axum::Error> + Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    // Even a refused dial must open with hello. A permanent refusal takes
    // precedence over the temporary absence of a workspace.
    if !send_hello(&mut socket).await {
        return;
    }
    if query.draft_id.is_some() || !matches!(query.root.as_deref(), None | Some("workspace")) {
        error_close(&mut socket, WORKSPACE_FILES_ONLY, "attach-failed").await;
        return;
    }
    if query.snapshot.as_deref().is_some_and(|flag| flag != "1") {
        error_close(&mut socket, "snapshot must be 1", "attach-failed").await;
        return;
    }
    doc_ws(socket, state, workspace, query, PUSH_ANSWER_LIMIT, expected).await;
}

/// Drive the same upgrade and socket pump over a schedule's transport, in
/// the gate's generation read at the call.
#[cfg(test)]
pub(crate) async fn schedule_ws<S>(socket: S, state: Arc<AppState>, query: DocQuery)
where
    S: Sink<Message, Error = axum::Error> + Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let workspace = state.workspace.test_workspace();
    let expected = state.workspace.gate.test_generation();
    upgraded_ws(socket, state, workspace, query, expected).await;
}

/// How long a document socket has, from the instant it read a push frame,
/// to hand that push's answer to its transport. A page that hears nothing
/// by then dials again, so past it the socket ends rather than answer late.
const PUSH_ANSWER_LIMIT: Duration = Duration::from_millis(2000);

/// An answer the socket owes its page: one push's, read at an instant whose
/// bound is `by`.
struct Owed {
    by: Instant,
    answer: Answer,
}

/// Where an owed answer stands.
enum Answer {
    /// The push runs in a task of its own.
    Running(JoinHandle<Result<u64, RefusedPush>>),
    /// The push answered at this position of the outbox: the count of frames
    /// queued to the attachment up to and including its answer.
    At(u64),
    /// The push was refused: its answer is the error frame, with what the
    /// page is told, and the close.
    Refused(RefusedPush),
    /// The outbox owns the error and close. Keep the answer's bound while
    /// writing all preceding frames and both parts of the terminal item.
    Closing,
}

impl Owed {
    fn closing(handle: &DocAttachHandle, by: Instant, message: &str, reason: &'static str) -> Self {
        // The state lock chooses whichever error ended this attachment
        // first. If already sealed or detached, drain the original ending.
        handle.error_close(error_frame(message, reason), 1008, reason);
        Self {
            by,
            answer: Answer::Closing,
        }
    }

    fn running(&self) -> bool {
        matches!(self.answer, Answer::Running(_))
    }

    /// Whether the answer is on the socket once the route has written
    /// `written` frames of the outbox.
    fn written_by(&self, written: u64) -> bool {
        matches!(self.answer, Answer::At(position) if written >= position)
    }

    /// What is owed once the push's result is in, the route having written
    /// `written` frames of the outbox: nothing when its answer is among them.
    fn settle(
        self,
        joined: Result<Result<u64, RefusedPush>, JoinError>,
        written: u64,
    ) -> Option<Self> {
        let answer = match joined {
            Ok(Ok(position)) if written >= position => return None,
            Ok(Ok(position)) => Answer::At(position),
            Ok(Err(refused)) => Answer::Refused(refused),
            // A push that did not return may have reached the store, which
            // is what `not-recorded` tells the page.
            Err(failed) => {
                tracing::warn!(error = %failed, "a document push's task did not return");
                Answer::Refused(RefusedPush::not_returned())
            }
        };
        Some(Self {
            by: self.by,
            answer,
        })
    }
}

/// The result of the push `owed` waits for. Polled only while one runs.
async fn pushed(owed: &mut Option<Owed>) -> Result<Result<u64, RefusedPush>, JoinError> {
    match owed {
        Some(Owed {
            answer: Answer::Running(task),
            ..
        }) => task.await,
        _ => std::future::pending().await,
    }
}

/// Run a push in a task of its own, so that it settles by its own deadline
/// whatever the socket does, and a socket that ends meanwhile cancels no
/// push whose store write has begun. The deadline counts from `read_at`, the
/// instant the socket read the push's frame, however late the task is first
/// polled. The task holds the attachment until the push settles.
fn spawn_push(
    handle: &Arc<DocAttachHandle>,
    read_at: Instant,
    workspace: Result<Arc<chan_workspace::Workspace>, StateAccessError>,
    version: u64,
    epoch: Option<String>,
    updates: Vec<WireUpdate>,
) -> JoinHandle<Result<u64, RefusedPush>> {
    let handle = Arc::clone(handle);
    tokio::spawn(async move {
        let workspace = match workspace {
            Ok(ref workspace) => Ok(workspace),
            Err(e) => Err(e),
        };
        handle
            .push_wire_at(
                read_at.into_std(),
                workspace,
                version,
                epoch.as_deref(),
                updates,
            )
            .await
    })
}

/// Holds a test sets, one per tenant root: the signal that the hold is
/// reached, and its release. Tests hold a push between the socket reading
/// its frame and the task starting, until a deadline or a competing attach
/// has passed, and a sync exchange right after its attach and between the
/// end of its attachment and its forced flush.
#[cfg(test)]
type PushTaskWaits = std::collections::HashMap<
    std::path::PathBuf,
    (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ),
>;

/// Test seam: the waits of [`PushTaskWaits`], keyed by the tenant's root.
#[cfg(test)]
static TEST_PUSH_TASK_WAITS: std::sync::LazyLock<std::sync::Mutex<PushTaskWaits>> =
    std::sync::LazyLock::new(Default::default);

/// Test seam: holds of a sync exchange whose attachment has ended, before
/// its forced flush, keyed by the tenant's root as [`PushTaskWaits`] are.
#[cfg(test)]
static TEST_FORCED_FLUSH_WAITS: std::sync::LazyLock<std::sync::Mutex<PushTaskWaits>> =
    std::sync::LazyLock::new(Default::default);

/// Test seam: holds of a sync exchange whose attach has just succeeded,
/// keyed by the tenant's root as [`PushTaskWaits`] are.
#[cfg(test)]
static TEST_SYNC_ATTACH_WAITS: std::sync::LazyLock<std::sync::Mutex<PushTaskWaits>> =
    std::sync::LazyLock::new(Default::default);

/// A dial can lose its client after extraction but before the operation
/// registers the upgrade callback. Both socket routes wait here.
#[cfg(all(test, unix))]
static TEST_UPGRADE_WAITS: std::sync::LazyLock<std::sync::Mutex<PushTaskWaits>> =
    std::sync::LazyLock::new(Default::default);

#[cfg(all(test, unix))]
pub(crate) async fn wait_before_upgrade(state: &AppState) {
    wait_if_held(&TEST_UPGRADE_WAITS, state).await;
}

/// Signal the read of the next push on this tenant, then wait for release.
#[cfg(test)]
fn test_wait_before_next_push_task(
    root: &std::path::Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    test_hold_next(&TEST_PUSH_TASK_WAITS, root)
}

/// Signal the next sync exchange on this tenant that ends its attachment
/// and is about to force its flush, then hold it there until released.
#[cfg(test)]
fn test_wait_before_next_forced_flush(
    root: &std::path::Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    test_hold_next(&TEST_FORCED_FLUSH_WAITS, root)
}

/// Signal the next sync exchange on this tenant whose attach succeeds, then
/// hold it there, attached, until released. A reset's tests hold an exchange
/// here too, across a swap of the workspace.
#[cfg(test)]
pub(in crate::path_gate) fn test_wait_after_next_sync_attach(
    root: &std::path::Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    test_hold_next(&TEST_SYNC_ATTACH_WAITS, root)
}

/// Set a hold in `waits` for the tenant at `root`: the receiver hears when
/// it is reached, and the sender lets it go.
#[cfg(test)]
fn test_hold_next(
    waits: &std::sync::Mutex<PushTaskWaits>,
    root: &std::path::Path,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let (signal, read) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    waits
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(root, (signal, released));
    (read, release)
}

/// The wait [`test_wait_before_next_push_task`] set for `state`'s tenant,
/// taken once.
#[cfg(test)]
async fn wait_before_push_task(state: &AppState) {
    wait_if_held(&TEST_PUSH_TASK_WAITS, state).await;
}

/// The hold [`test_wait_before_next_forced_flush`] set for `state`'s tenant,
/// taken once.
#[cfg(test)]
async fn wait_before_forced_flush(state: &AppState) {
    wait_if_held(&TEST_FORCED_FLUSH_WAITS, state).await;
}

/// The hold [`test_wait_after_next_sync_attach`] set for `state`'s tenant,
/// taken once.
#[cfg(test)]
async fn wait_after_sync_attach(state: &AppState) {
    wait_if_held(&TEST_SYNC_ATTACH_WAITS, state).await;
}

/// The hold `waits` has for `state`'s tenant, taken once: say it is reached,
/// then wait until it is let go or dropped.
#[cfg(test)]
async fn wait_if_held(waits: &std::sync::Mutex<PushTaskWaits>, state: &AppState) {
    let root = std::fs::canonicalize(&state.workspace.root)
        .unwrap_or_else(|_| state.workspace.root.clone());
    let taken = waits
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&root);
    if let Some((signal, released)) = taken {
        let _ = signal.send(());
        let _ = released.await;
    }
}

/// How a write to the socket ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wrote {
    Sent,
    /// The transport failed: the page is gone.
    Gone,
    /// An answer was owed and its bound passed first.
    Expired,
}

/// Write one frame. While an answer is owed the write is bounded by that
/// answer's instant ([`bounded_send`]), and the push's result, when it
/// arrives meanwhile, is taken in at once: `written` counts the outbox frames
/// already on the socket, this one not among them.
async fn write<S>(socket: &mut S, message: Message, owed: &mut Option<Owed>, written: u64) -> Wrote
where
    S: Sink<Message, Error = axum::Error> + Unpin,
{
    let mut send = socket.send(message);
    loop {
        let Some(by) = owed.as_ref().map(|owed| owed.by) else {
            return if send.await.is_ok() {
                Wrote::Sent
            } else {
                Wrote::Gone
            };
        };
        let running = owed.as_ref().is_some_and(Owed::running);
        tokio::select! {
            biased;
            sent = bounded_send(&mut send, by) => {
                return match sent {
                    Some(Ok(())) => Wrote::Sent,
                    Some(Err(_)) => Wrote::Gone,
                    None => Wrote::Expired,
                };
            }
            joined = pushed(owed), if running => {
                *owed = owed.take().and_then(|due| due.settle(joined, written));
            }
            () = tokio::time::sleep_until(by) => return Wrote::Expired,
        }
    }
}

/// `send`, polled only while `by` has not passed, the instant looked at
/// before every poll: past it, none, and the send is not polled again, so no
/// frame is handed to the transport once the bound has passed, not even one
/// whose transport turned ready at that same poll.
fn bounded_send<F>(
    send: &mut F,
    by: Instant,
) -> impl std::future::Future<Output = Option<F::Output>> + '_
where
    F: std::future::Future + Unpin,
{
    std::future::poll_fn(move |cx| {
        if Instant::now() >= by {
            return std::task::Poll::Ready(None);
        }
        std::pin::Pin::new(&mut *send).poll(cx).map(Some)
    })
}

/// The socket of one document attachment, generic over its transport so a
/// test can drive it. Within `answer_limit` of reading a push frame it
/// hands that push's answer to the transport, or ends the connection. Its
/// attach is admitted in the generation `expected`, which the attachment
/// keeps for its pushes. The socket is a top-level operation of the path
/// gate's checks.
async fn doc_ws<S>(
    socket: S,
    state: Arc<AppState>,
    workspace: Result<Arc<chan_workspace::Workspace>, StateAccessError>,
    query: DocQuery,
    answer_limit: Duration,
    expected: u64,
) where
    S: Sink<Message, Error = axum::Error> + Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    crate::path_gate::top_level(doc_socket(
        socket,
        state,
        workspace,
        query,
        answer_limit,
        expected,
    ))
    .await;
}

async fn doc_socket<S>(
    mut socket: S,
    state: Arc<AppState>,
    workspace: Result<Arc<chan_workspace::Workspace>, StateAccessError>,
    query: DocQuery,
    answer_limit: Duration,
    expected: u64,
) where
    S: Sink<Message, Error = axum::Error> + Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);
    // An id is read only beside a version: without one the attach is a
    // first attach and gets a snapshot whatever it names.
    let resume = query.version.map(|version| Resume {
        version,
        epoch: query.epoch.as_deref(),
    });
    let request = match AttachRequest::wire(
        resume,
        query.client.as_deref(),
        query.base_sha256.as_deref(),
        query.snapshot.is_some(),
    ) {
        Ok(request) => request,
        Err(e) => {
            error_close(&mut socket, &e.to_string(), "attach-failed").await;
            return;
        }
    };
    let workspace = match workspace {
        Ok(ws) => ws,
        Err(e) => {
            error_close(&mut socket, &e.to_string(), "no-workspace").await;
            return;
        }
    };
    let mut handle = match state
        .workspace
        .docs
        .attach_request(
            &workspace,
            &query.path,
            &query.w,
            request,
            &state.self_writes,
            expected,
        )
        .await
    {
        Ok(handle) => handle,
        Err(AttachError::Moved {
            from,
            to,
            epoch,
            intent_id,
        }) => {
            let frame = moved_frame(from, to, epoch, intent_id, true);
            for message in goodbye(frame, 1000, "moved") {
                if socket.send(message).await.is_err() {
                    break;
                }
            }
            return;
        }
        Err(e) => {
            // The error FRAME must precede the close: its reason is
            // what stops the page from redialing a path that cannot
            // attach, and a busy path's tells it to dial again.
            let reason = match e {
                AttachError::MoveUnverified => "move-unverified",
                AttachError::RecordTooLarge => "doc-too-large",
                AttachError::Busy => "path-busy",
                _ => "attach-failed",
            };
            error_close(&mut socket, &e.to_string(), reason).await;
            return;
        }
    };
    // The socket holds no workspace past its attach: an open tab must not
    // keep a storage reset or a metadata import from draining it. Nothing
    // the socket does from here reads the workspace.
    drop(workspace);
    let mut frames = handle.take_items();
    // Shared with the task of a push, which holds it until the push settles.
    let handle = Arc::new(handle);
    let mut shutdown_rx = state.shutdown_rx.clone();
    // Counted until the socket ends, so an exit waits for it to tell its
    // page what became of its text.
    let _telling = state.tenant_stop.telling();
    let mut tasks_ended = state.tenant_stop.tasks_ended();
    // Set once the tenant is told to shut down. The socket then stops
    // reading and forwards its session's frames until the close's last one
    // has gone out, the outbox ending after it, and only then closes: the
    // page hears whether its text is kept, or lost on the server, before its
    // transport ends. It waits for that close until this instant, or until
    // the tenant's tasks have ended without it.
    let mut shutting_down: Option<Instant> = None;
    // Count only outbox positions. A terminal item owns both the error and
    // the close, and no further position can follow it.
    let mut written: u64 = 0;
    // The answer of the push read last, from the instant its frame was read
    // until the socket holds it. No client frame is read meanwhile, so one
    // socket's pushes keep their order and it owes at most one answer.
    let mut owed: Option<Owed> = None;

    loop {
        if let Some(Owed {
            by,
            answer: Answer::Refused(refused),
        }) = &owed
        {
            let reason = push_error_reason(refused.error());
            owed = Some(Owed::closing(&handle, *by, refused.told(), reason));
        }
        let due = owed.as_ref().map(|owed| owed.by);
        let running = owed.as_ref().is_some_and(Owed::running);
        // A select guard alone is checked just once. If the socket and
        // terminal item wake together, polling the socket could consume a
        // client close and prevent delivery of the queued refusal. The
        // outbox wakes this select when the attachment ends.
        let incoming = std::future::poll_fn(|cx| {
            if handle.terminated() {
                std::task::Poll::Pending
            } else {
                std::pin::Pin::new(&mut socket).poll_next(cx)
            }
        });
        tokio::select! {
            biased;
            changed = shutdown_rx.changed(), if shutting_down.is_none() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutting_down = Some(
                        Instant::now() + crate::routes::editor_socket_shutdown_grace(&state),
                    );
                }
            }
            msg = incoming, if shutting_down.is_none() && owed.is_none() => {
                let read_at = Instant::now();
                // A replacement can end this attachment while select waits.
                if handle.terminated() {
                    continue;
                }
                let Some(msg) = msg else { break };
                match msg {
                    Ok(Message::Text(text)) => match serde_json::from_str::<ClientFrame>(&text) {
                        Ok(ClientFrame::Push { version, epoch, updates }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            // A stale base is not an error: the session
                            // answers `push-stale` on the outbox. The push is
                            // given what the tenant answers for the workspace
                            // now, and holds it only while it runs.
                            let workspace = state
                                .workspace
                                .snapshot()
                                .map(|(workspace, _)| workspace);
                            #[cfg(test)]
                            wait_before_push_task(&state).await;
                            let task =
                                spawn_push(&handle, read_at, workspace, version, epoch, updates);
                            owed = Some(Owed {
                                by: read_at + answer_limit,
                                answer: Answer::Running(task),
                            });
                        }
                        Ok(ClientFrame::Pull { version, epoch }) => {
                            handle.pull(version, epoch.as_deref());
                        }
                        Ok(ClientFrame::Cursor { anchor, head }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            handle.cursor(anchor, head);
                        }
                        Err(e) => {
                            // A frame this route cannot parse means a
                            // desynced or drifted peer: per the contract,
                            // error loudly and close, never a silent drop.
                            owed = Some(Owed::closing(
                                &handle,
                                read_at + answer_limit,
                                &format!("invalid doc frame: {e}"),
                                "malformed-frame",
                            ));
                        }
                    },
                    // The contract is JSON text frames only; binary is a
                    // drifted peer, same loud path as malformed JSON.
                    Ok(Message::Binary(_)) => {
                        owed = Some(Owed::closing(
                            &handle,
                            read_at + answer_limit,
                            "binary frames are not in the doc contract",
                            "malformed-frame",
                        ));
                    }
                    Ok(Message::Close(_)) => {
                        crate::routes::flush_client_close(&mut socket).await;
                        break;
                    }
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                    Err(_) => break,
                }
            }
            joined = pushed(&mut owed), if running => {
                owed = owed.take().and_then(|due| due.settle(joined, written));
            }
            // The answer is not on the socket by its bound: the socket is
            // dropped with no close handshake, which its page takes as an
            // unanswered push and dials again.
            () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)),
                if due.is_some() => break,
            frame = frames.recv() => {
                match frame {
                    // Frames are pre-serialized under the session state
                    // lock; forward verbatim so per-socket order stays
                    // version-consistent.
                    Some(OutItem::Frame(raw)) => {
                        let wrote = write(&mut socket, Message::text(raw), &mut owed, written).await;
                        if wrote != Wrote::Sent {
                            break;
                        }
                        written += 1;
                        if owed.as_ref().is_some_and(|owed| owed.written_by(written)) {
                            owed = None;
                        }
                    }
                    Some(OutItem::ErrorClose { frame, code, reason }) => {
                        // This item settles even a raced push. Do not wait
                        // for its task or let a late result send a refusal.
                        owed = Some(Owed {
                            by: due.unwrap_or_else(|| Instant::now() + answer_limit),
                            answer: Answer::Closing,
                        });
                        for part in goodbye(frame, code, reason) {
                            if write(&mut socket, part, &mut owed, written).await != Wrote::Sent {
                                break;
                            }
                        }
                        break;
                    }
                    // Outbox senders gone: registry teardown (`closed`
                    // was the final frame, but for the process's exit) or
                    // this attach was evicted.
                    None => {
                        crate::routes::at_editor_socket_end(&state).await;
                        let stopping = shutting_down.is_some() || *shutdown_rx.borrow();
                        let close = crate::routes::editor_close_frame(&state, stopping, "doc session closed");
                        let close = Message::Close(Some(close));
                        let _ = write(&mut socket, close, &mut owed, written).await;
                        break;
                    }
                }
            }
            () = crate::routes::editor_close_unanswered(shutting_down, &mut tasks_ended),
                if shutting_down.is_some() =>
            {
                if handle.terminated() {
                    continue;
                }
                // The close's frames did not come: the page hears what the
                // session shows of its text, then, at a close for good,
                // that its live editing ended, as the close would have said;
                // at the process's exit the socket closes as the server goes.
                let stop = state.tenant_stop.kind();
                if let Some(frame) = handle.unconfirmed_at_shutdown(stop) {
                    let wrote = write(&mut socket, Message::text(frame), &mut owed, written).await;
                    if wrote == Wrote::Expired {
                        break;
                    }
                }
                if stop == chan_library::StopKind::Close {
                    let closed = serde_json::to_string(&ServerFrame::Closed { reason: "shutdown" })
                        .unwrap_or_else(|_| r#"{"type":"closed","reason":"shutdown"}"#.to_string());
                    let wrote = write(&mut socket, Message::text(closed), &mut owed, written).await;
                    if wrote == Wrote::Expired {
                        break;
                    }
                }
                let close = Message::Close(Some(crate::routes::editor_close_frame(
                    &state,
                    true,
                    "doc session closed",
                )));
                let _ = write(&mut socket, close, &mut owed, written).await;
                break;
            }
        }
    }
    // Dropping `handle` detaches, once a push still running has settled and
    // let go of its own: cursor-gone fan; a 1->0 transition stamps the
    // detach grace and requests a prompt flush.
}

/// Body of `POST /api/doc/sync`: a socket's dial, named, at most one of its
/// `push` frames, and whether to force a flush after them.
#[derive(Debug, Deserialize)]
pub struct SyncBody {
    /// Workspace-relative POSIX path of the document.
    path: String,
    /// The window the attachment labels.
    w: String,
    /// The client the attachment is named for: an exchange settles as a
    /// named socket's does.
    client: String,
    /// The page's client session, as a socket's dial names it. The exchange
    /// ends with its request, so it holds no connection for one.
    #[serde(rename = "h")]
    _holder: Option<String>,
    epoch: Option<String>,
    version: Option<u64>,
    base_sha256: Option<String>,
    /// A hint of the file's time, as a socket's dial carries it: checked,
    /// not used.
    mtime_ns: Option<String>,
    /// `1` asks for a snapshot.
    snapshot: Option<u64>,
    root: Option<String>,
    draft_id: Option<String>,
    /// One socket `push` frame, held raw: only its header, and that its
    /// updates are an array, are read before the attach, and its updates are
    /// decoded only after a resume.
    push: Option<Box<RawValue>>,
    #[serde(default)]
    flush: bool,
}

/// What a sync's `push` says of itself before its updates are read.
#[derive(Deserialize)]
struct PushHeader {
    #[serde(rename = "type")]
    kind: String,
    version: u64,
    epoch: Option<String>,
    /// The updates, required and an array: each element is skipped unread,
    /// so none is decoded or kept here.
    #[serde(rename = "updates")]
    _updates: Vec<serde::de::IgnoredAny>,
}

impl SyncBody {
    /// Why no exchange can start from this body, decided before the registry
    /// is asked for anything, in this order: another file root, a snapshot
    /// flag other than 1, half a base, a hash with no base, a time hint that
    /// is not a non-negative 64-bit integer, a push beside a forced snapshot
    /// or with no base, and a push that is not a `push` naming exactly the
    /// request's base with an array of updates. The header, and that its
    /// updates are an array, are all of the push read here: the updates are
    /// decoded only after a resume.
    fn refusal(&self) -> Option<&'static str> {
        if self.draft_id.is_some() || !matches!(self.root.as_deref(), None | Some("workspace")) {
            return Some(WORKSPACE_FILES_ONLY);
        }
        if self.snapshot.is_some_and(|flag| flag != 1) {
            return Some("snapshot must be 1");
        }
        if self.epoch.is_some() != self.version.is_some() {
            return Some("epoch and version name a base only together");
        }
        if self.base_sha256.is_some() && self.epoch.is_none() {
            return Some("base_sha256 needs the base it hashes: epoch and version");
        }
        if self
            .mtime_ns
            .as_deref()
            .is_some_and(|hint| !non_negative_i64(hint))
        {
            return Some("mtime_ns must be the decimal string of a non-negative 64-bit integer");
        }
        let push = self.push.as_deref()?;
        if self.snapshot.is_some() {
            return Some("a push cannot go with a forced snapshot");
        }
        let (Some(epoch), Some(version)) = (self.epoch.as_deref(), self.version) else {
            return Some("a push needs the base it was made on: epoch and version");
        };
        // A struct also decodes from an array: only an object is a frame.
        let header = Some(push.get())
            .filter(|raw| raw.trim_start().starts_with('{'))
            .and_then(|raw| serde_json::from_str::<PushHeader>(raw).ok());
        match header {
            Some(header)
                if header.kind == "push"
                    && header.version == version
                    && header.epoch.as_deref() == Some(epoch) =>
            {
                None
            }
            _ => Some(
                "push must be a push frame naming the request's epoch and version, with an array \
                 of updates",
            ),
        }
    }
}

/// Whether `text` is the decimal digits of a non-negative 64-bit integer.
fn non_negative_i64(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && text.parse::<i64>().is_ok()
}

/// What a sync with no answer is told: what it did is not known, and an
/// attach of its client tells it.
const SYNC_UNANSWERED: &str = "the document sync did not answer in time; what it did is not \
     known, and an attach of the same client at the same base tells it";

/// What a sync is told whose session closed as the server stopped, before
/// its attachment ended: the close told the attachment nothing, so what the
/// exchange did is not known, and an attach of its client tells it.
const SYNC_CLOSED_AT_EXIT: &str = "the document session closed as the server stopped; what the \
     sync did is not known, and an attach of the same client at the same base tells it";

impl TenantWorkspace {
    /// One exchange of a document socket over HTTP, `POST /api/doc/sync`, on
    /// the body its admit binds. A body no exchange can start from is
    /// refused 400 before the registry is asked for anything
    /// ([`SyncBody::refusal`]). The exchange itself runs in a task of its own
    /// ([`sync_exchange`]), so a request its client drops, or whose answer is
    /// late, cancels nothing the exchange began: its attach, its push and its
    /// flush settle, and its attachment ends. The answer is owed within
    /// [`PUSH_ANSWER_LIMIT`] of the instant the operation is called, the body
    /// read by then, as a socket owes a push's from the read of its frame;
    /// past it, and for a task that did not return, the route answers 503.
    ///
    /// The exchange's attach, its push's acceptance and its forced flush are
    /// each judged in the generation the admit was minted in: an exchange
    /// minted before a reset or an import began another is 503 `path_busy`
    /// at its attach, and one attached before it ends with the `resetting`
    /// error frame at its push or the flush error frame at its flush.
    ///
    /// An admit that is not this tenant's own for this operation is refused
    /// before the body is looked at, with no exchange begun.
    pub(crate) async fn op_doc_sync(
        &self,
        state: &Arc<AppState>,
        admit: Admit<DocSync>,
    ) -> Response {
        let (body, expected) = match admit.verify_on(self, state) {
            Ok(Admitted {
                input, expected, ..
            }) => (input, expected),
            Err(refused) => return refused.into_response(),
        };
        doc_sync(Arc::clone(state), body, PUSH_ANSWER_LIMIT, expected).await
    }
}

/// The sync of [`TenantWorkspace::op_doc_sync`] in the generation `expected`,
/// which owes its answer within `answer_limit` of the instant it is called,
/// the body read by then, so a test can choose a bound.
async fn doc_sync(
    state: Arc<AppState>,
    body: SyncBody,
    answer_limit: Duration,
    expected: u64,
) -> Response {
    let read = Instant::now();
    if let Some(refusal) = body.refusal() {
        return err(StatusCode::BAD_REQUEST, refusal.to_string());
    }
    let exchange = tokio::spawn(crate::path_gate::carry(sync_exchange(
        state,
        body,
        read,
        read + answer_limit,
        expected,
    )));
    match tokio::time::timeout_at(read + answer_limit, exchange).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(failed)) => {
            tracing::warn!(error = %failed, "a document sync's task did not return");
            err(StatusCode::SERVICE_UNAVAILABLE, SYNC_UNANSWERED.to_string())
        }
        Err(_) => err(StatusCode::SERVICE_UNAVAILABLE, SYNC_UNANSWERED.to_string()),
    }
}

/// The exchange of [`TenantWorkspace::op_doc_sync`], in a socket's order: the
/// `hello`, a dial the attach can never take refused before the workspace is
/// looked at, the named attach and its answer, the push after a resume, the
/// attachment ended and its frames taken, then the forced flush. A refusal a
/// socket hears as an `error` frame is the answer's last frame; a missing
/// workspace and a rotation a later attach of the same request can take are
/// 503, and so is a session that a close at the process's exit took before
/// the attachment ended, which tells the attachment nothing, neither `closed`
/// nor an `error` ([`SYNC_CLOSED_AT_EXIT`]): the frames would stop short
/// with nothing saying why. The attach and the forced flush are admitted in
/// the generation `expected`, which the attachment keeps for its push.
async fn sync_exchange(
    state: Arc<AppState>,
    mut body: SyncBody,
    read: Instant,
    answer_by: Instant,
    expected: u64,
) -> Response {
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);
    let mut frames = vec![hello_frame()];
    // An id is read only beside a version, as on the socket.
    let resume = body.version.map(|version| Resume {
        version,
        epoch: body.epoch.as_deref(),
    });
    // A permanent refusal comes before the workspace's absence, which
    // passes, as on the socket.
    // The attach's admission to its path ends with the answer's budget.
    let request = match AttachRequest::wire(
        resume,
        Some(&body.client),
        body.base_sha256.as_deref(),
        body.snapshot.is_some(),
    ) {
        Ok(request) => request.admitted_by(answer_by),
        Err(e) => {
            frames.push(error_frame(&e.to_string(), "attach-failed"));
            return frames_answer(&frames);
        }
    };
    let workspace = match state.workspace.snapshot().map(|(workspace, _)| workspace) {
        Ok(workspace) => workspace,
        Err(e) => return workspace_unavailable(&e),
    };
    let handle = match state
        .workspace
        .docs
        .attach_request(
            &workspace,
            &body.path,
            &body.w,
            request,
            &state.self_writes,
            expected,
        )
        .await
    {
        Ok(handle) => handle,
        Err(AttachError::Moved {
            from,
            to,
            epoch,
            intent_id,
        }) => {
            frames.push(moved_frame(from, to, epoch, intent_id, true));
            return frames_answer(&frames);
        }
        Err(AttachError::Busy) => return crate::error::path_busy_response(),
        Err(e) => {
            let reason = match e {
                AttachError::MoveUnverified => "move-unverified",
                AttachError::RecordTooLarge => "doc-too-large",
                _ => "attach-failed",
            };
            frames.push(error_frame(&e.to_string(), reason));
            return frames_answer(&frames);
        }
    };
    #[cfg(test)]
    wait_after_sync_attach(&state).await;
    // Only a forced flush reads the workspace past the attach.
    let workspace = body.flush.then_some(workspace);
    // A reset names no base the push was made on: the push is not tried. The
    // raw push is let go here, decoded or skipped.
    let decoded = body.push.take().filter(|_| handle.resumed()).map(|raw| {
        #[cfg(test)]
        state
            .workspace
            .docs
            .attach_probe
            .decodes
            .fetch_add(1, Ordering::SeqCst);
        decode_push(&raw)
    });
    // The position of the push's answer in the attachment's stream.
    let mut answered_at = None;
    match decoded {
        Some(Ok((version, epoch, updates))) => {
            state
                .last_activity
                .store(now_unix_secs(), Ordering::Relaxed);
            #[cfg(test)]
            wait_before_push_task(&state).await;
            // As a socket's push, given what the tenant answers for the
            // workspace now.
            let current = state.workspace.snapshot().map(|(workspace, _)| workspace);
            let current = match current {
                Ok(ref workspace) => Ok(workspace),
                Err(e) => Err(e),
            };
            let pushed = handle
                .push_wire_at(read.into_std(), current, version, epoch.as_deref(), updates)
                .await;
            match pushed {
                Ok(position) => answered_at = Some(position),
                Err(refused) => {
                    let reason = push_error_reason(refused.error());
                    // The state lock chooses whichever error ended this
                    // attachment first.
                    handle.error_close(error_frame(refused.told(), reason), 1008, reason);
                }
            }
        }
        Some(Err(message)) => {
            handle.error_close(
                error_frame(&message, "malformed-frame"),
                1008,
                "malformed-frame",
            );
        }
        None => {}
    }
    let Ended {
        items,
        session,
        live,
    } = handle.end();
    // The exchange is over where the session ended the attachment first, by
    // a supersede, a rotation or a close, or where a terminal item ended its
    // stream: no flush follows, as none would on the socket.
    let mut over = !live;
    let mut failed = false;
    // Whether the stream says why it ended: a terminal item, or a close's
    // `closed`.
    let mut told = false;
    for (position, item) in (1..).zip(items) {
        match item {
            OutItem::Frame(frame) => {
                failed |= answered_at == Some(position) && frame_is(&frame, "push-failed");
                if frame_is(&frame, "moved") {
                    frames.push(frame);
                    over = true;
                    told = true;
                    break;
                }
                told |= !live && frame_is(&frame, "closed");
                frames.push(frame);
            }
            OutItem::ErrorClose { frame, .. } => {
                frames.push(frame);
                over = true;
                told = true;
                break;
            }
        }
    }
    // Only a close at the process's exit ends an attachment telling it
    // nothing: what the exchange did is not known.
    if !live && !told {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            SYNC_CLOSED_AT_EXIT.to_string(),
        );
    }
    // The attachment is gone, so no flush waits with one registered.
    if let Some(workspace) = workspace.filter(|_| !over && !failed) {
        #[cfg(test)]
        wait_before_forced_flush(&state).await;
        // The attach's admission went with its answer: the flush is admitted
        // to the path again, by the exchange's answer deadline.
        frames.push(
            state
                .workspace
                .docs
                .forced_flush(
                    &session,
                    &workspace,
                    &state.self_writes,
                    answer_by,
                    expected,
                )
                .await,
        );
    }
    frames_answer(&frames)
}

/// A sync's push decoded as a socket decodes a frame: its base and its
/// updates, or the words of the socket's `malformed-frame`.
fn decode_push(raw: &RawValue) -> Result<(u64, Option<String>, Vec<WireUpdate>), String> {
    match serde_json::from_str::<ClientFrame>(raw.get()) {
        Ok(ClientFrame::Push {
            version,
            epoch,
            updates,
        }) => Ok((version, epoch, updates)),
        // The header says `push`, which decodes as no other frame.
        Ok(_) => Err("invalid doc frame: a sync carries a push".to_string()),
        Err(e) => Err(format!("invalid doc frame: {e}")),
    }
}

/// The 503 of a sync that finds no workspace: a reset's or an import's hold
/// as every route answers it, or none at all.
fn workspace_unavailable(e: &StateAccessError) -> Response {
    match e {
        StateAccessError::Missing => err(StatusCode::SERVICE_UNAVAILABLE, e.to_string()),
        StateAccessError::Busy | StateAccessError::Reopening => err_state(e),
    }
}

/// Whether `frame`, a serialized server frame, is of type `kind`.
fn frame_is(frame: &str, kind: &str) -> bool {
    #[derive(Deserialize)]
    struct Typed {
        #[serde(rename = "type")]
        kind: String,
    }
    serde_json::from_str::<Typed>(frame).is_ok_and(|typed| typed.kind == kind)
}

/// `200 {"frames":[...]}`, each frame embedded as the JSON text it was
/// serialized to, in order.
fn frames_answer(frames: &[String]) -> Response {
    let body = format!(r#"{{"frames":[{}]}}"#, frames.join(","));
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// Map a rejected push onto the contract's `error.reason` values.
fn push_error_reason(e: &PushError) -> &'static str {
    match e {
        PushError::Superseded => "superseded",
        PushError::BadSeq => "bad-seq",
        PushError::BehindReceipt => "behind-receipt",
        PushError::VersionOverflow => "version-overflow",
        PushError::ReservedClientId(_) => "reserved-client-id",
        PushError::Apply(ApplyError::DocTooLarge { .. }) => "doc-too-large",
        PushError::Apply(_) => "bad-changeset",
        PushError::Closed => "session-closed",
        PushError::WrongEpoch => "wrong-epoch",
        PushError::Resetting => "resetting",
        PushError::Removed => "removed",
        PushError::Moving => "moving",
        PushError::NotRecorded => "not-recorded",
    }
}

/// The opening `hello`, naming [`CAPS`]. A frame that cannot be serialized
/// falls back to a bare `hello`, which promises nothing.
fn hello_frame() -> String {
    serde_json::to_string(&ServerFrame::Hello { caps: CAPS })
        .unwrap_or_else(|_| r#"{"type":"hello"}"#.to_string())
}

/// Send the opening `hello` ([`hello_frame`]). False when the peer is
/// already gone.
async fn send_hello<S: Sink<Message> + Unpin>(socket: &mut S) -> bool {
    socket.send(Message::text(hello_frame())).await.is_ok()
}

/// Before registration there is no outbox. A failed dial sends the error
/// and its policy close directly.
async fn error_close<S>(socket: &mut S, message: &str, reason: &'static str)
where
    S: Sink<Message> + Unpin,
{
    for frame in goodbye(error_frame(message, reason), 1008, reason) {
        let _ = socket.send(frame).await;
    }
}

pub(in crate::path_gate) fn moved_frame(
    from: String,
    to: String,
    epoch: String,
    intent_id: String,
    done: bool,
) -> String {
    serde_json::to_string(&ServerFrame::Moved {
        from,
        to,
        epoch,
        intent_id,
        done,
    })
    .expect("a moved frame has only strings and a flag")
}

fn error_frame(message: &str, reason: &'static str) -> String {
    serde_json::to_string(&ServerFrame::Error {
        message: message.to_string(),
        reason,
    })
    .expect("an error frame has only string fields")
}

/// The frames of the contract's loud goodbye: an `error` frame naming the
/// reason, then a policy-violation close.
fn goodbye(frame: String, code: u16, reason: &'static str) -> [Message; 2] {
    [
        Message::text(frame),
        Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })),
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::path_gate::doc_sessions::changes::{apply_all, replace_diff, utf16_len, UpdateJson};
    use crate::path_gate::doc_sessions::{flush_session, DocAttachHandle, DocRegistry};
    use crate::self_writes::SelfWrites;
    use chan_workspace::{WatchEvent, WatchKind, Workspace};
    use serde_json::Value;
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    /// The socket's bound on a push's answer, driven over a transport the test
    /// controls: a kernel socket's buffers would take the frames a page that
    /// reads nothing leaves unread.
    mod answer_bound {
        use super::*;
        use chan_workspace::sidecar_store::stages::{self, Stage};
        use std::pin::Pin;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll};
        use tokio::sync::Semaphore;

        /// The tests' bound on an answer.
        const LIMIT: Duration = Duration::from_millis(800);
        /// The tests' deadline of a push, inside [`LIMIT`] as a push's own
        /// deadline is inside [`PUSH_ANSWER_LIMIT`].
        const PUSH_DEADLINE: Duration = Duration::from_millis(600);
        /// How late past its bound a socket may end and still count as ended
        /// by it, for a loaded host's scheduling.
        const SLACK: Duration = Duration::from_millis(1000);
        /// How long a test waits for one thing it expects.
        const WAIT: Duration = Duration::from_secs(5);
        /// Credit for every frame a test writes.
        const TAKES_ALL: usize = 1 << 16;
        /// The record of `a.md` in the editor-session store.
        const RECORD: &str = "v1/documents/a.md.json";

        /// What the transport saw, in order.
        #[derive(Debug)]
        enum Seen {
            /// The route read a frame of the page, at this instant.
            Read(Instant),
            /// The transport took a frame the route wrote.
            Wrote(Message),
        }

        /// A transport the test drives. The page's frames come from a channel,
        /// and a frame the route writes is taken only against a credit, so a
        /// write with no credit left waits as a write to a page that reads
        /// nothing does. Each frame read and each frame taken is told on
        /// `seen`.
        struct Pipe {
            page: mpsc::UnboundedReceiver<Message>,
            seen: mpsc::UnboundedSender<Seen>,
            taken: Pin<Box<dyn Sink<Message, Error = axum::Error> + Send>>,
        }

        impl Pipe {
            fn new(
                page: mpsc::UnboundedReceiver<Message>,
                seen: mpsc::UnboundedSender<Seen>,
                credit: Arc<Semaphore>,
            ) -> Self {
                let taken = futures::sink::unfold(
                    (seen.clone(), credit),
                    |(seen, credit), message: Message| async move {
                        credit.acquire().await.map_err(axum::Error::new)?.forget();
                        let _ = seen.send(Seen::Wrote(message));
                        Ok::<_, axum::Error>((seen, credit))
                    },
                );
                Self {
                    page,
                    seen,
                    taken: Box::pin(taken),
                }
            }
        }

        impl Stream for Pipe {
            type Item = Result<Message, axum::Error>;

            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                let polled = self.page.poll_recv(cx);
                if let Poll::Ready(Some(_)) = polled {
                    let _ = self.seen.send(Seen::Read(Instant::now()));
                }
                polled.map(|message| message.map(Ok))
            }
        }

        impl Sink<Message> for Pipe {
            type Error = axum::Error;

            fn poll_ready(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                self.taken.as_mut().poll_ready(cx)
            }

            fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
                self.taken.as_mut().start_send(item)
            }

            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                self.taken.as_mut().poll_flush(cx)
            }

            fn poll_close(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                self.taken.as_mut().poll_close(cx)
            }
        }

        /// The `type` of a server frame, or the frame itself when it has none.
        fn frame_type(raw: &str) -> String {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|frame| frame["type"].as_str().map(str::to_string))
                .unwrap_or_else(|| raw.to_string())
        }

        /// `read`, a written frame's type, or `close` and its code.
        fn named(seen: &Seen) -> String {
            match seen {
                Seen::Read(_) => "read".to_string(),
                Seen::Wrote(Message::Text(text)) => frame_type(text.as_str()),
                Seen::Wrote(Message::Close(frame)) => {
                    format!("close {}", frame.as_ref().map_or(0, |frame| frame.code))
                }
                Seen::Wrote(other) => format!("{other:?}"),
            }
        }

        impl Route {
            /// The socket of a page that dials `path` with no client, as an
            /// upgrade runs it: its hello first.
            fn upgraded(state: &Arc<AppState>, path: &str) -> Self {
                Self::upgraded_naming(state, path, None)
            }

            /// [`Route::upgraded`], the page naming `client`, if any.
            fn upgraded_naming(state: &Arc<AppState>, path: &str, client: Option<&str>) -> Self {
                let (page, from_page) = mpsc::unbounded_channel();
                let (told, seen) = mpsc::unbounded_channel();
                let pipe = Pipe::new(from_page, told, Arc::new(Semaphore::new(TAKES_ALL)));
                let query = DocQuery {
                    h: None,
                    path: path.to_string(),
                    w: "win-1".to_string(),
                    client: client.map(str::to_string),
                    base_sha256: None,
                    snapshot: None,
                    version: None,
                    epoch: None,
                    root: None,
                    draft_id: None,
                };
                let workspace = state.workspace.test_workspace();
                let ended = tokio::spawn(upgraded_ws(
                    pipe,
                    Arc::clone(state),
                    workspace,
                    query,
                    state.workspace.gate.test_generation(),
                ));
                Self { page, seen, ended }
            }

            /// The text frames the socket wrote up to its close, then the
            /// close's code and reason; `None` when no close came.
            async fn written_until_close(&mut self) -> (Vec<String>, Option<(u16, String)>) {
                let mut texts = Vec::new();
                while let Ok(Some(seen)) = tokio::time::timeout(WAIT, self.seen.recv()).await {
                    match seen {
                        Seen::Wrote(Message::Text(text)) => texts.push(text.to_string()),
                        Seen::Wrote(Message::Close(frame)) => {
                            let close = frame.map(|frame| (frame.code, frame.reason.to_string()));
                            return (texts, close);
                        }
                        _ => {}
                    }
                }
                (texts, None)
            }
        }

        /// A dial whose path the gate does not admit by the admission's
        /// deadline hears its hello, a `path-busy` error and a 1008 close
        /// naming it, never `attach-failed`; a redial once the path is free
        /// attaches.
        #[tokio::test(start_paused = true)]
        async fn a_dial_of_a_held_path_hears_path_busy_and_a_redial_attaches() {
            let (_cfg, _root, state) = note_state();
            let held = crate::path_gate::top_level(state.workspace.gate.admit(
                crate::path_gate::Op::Attach,
                state.workspace.gate.test_generation(),
                vec!["a.md".to_owned()],
                None,
            ))
            .await
            .expect("the test holds the path");
            let start = tokio::time::Instant::now();
            let mut socket = Route::upgraded(&state, "a.md");
            let (texts, close) = socket.written_until_close().await;
            assert_eq!(start.elapsed(), crate::path_gate::ADMISSION_WAIT);
            let frames: Vec<Value> = texts
                .iter()
                .map(|text| serde_json::from_str(text).expect("server frames are JSON"))
                .collect();
            assert_eq!(
                frames,
                [
                    serde_json::json!({"type": "hello", "caps": ["durable-ack", "lineage"]}),
                    serde_json::json!({"type": "error", "reason": "path-busy", "message": "path busy"}),
                ]
            );
            assert_eq!(close, Some((1008, "path-busy".to_string())));
            assert!(
                state.workspace.docs.get("a.md").is_none(),
                "nothing attached"
            );

            drop(held);
            let mut redial = Route::upgraded(&state, "a.md");
            assert_eq!(
                (redial.next().await, redial.next().await),
                ("hello".to_string(), "snapshot".to_string()),
                "a redial attaches once the path is free"
            );
        }

        /// A dial of a session a move holds, its mark set and its io lock let
        /// go, hears its hello, a `path-busy` error and a 1008 close naming
        /// it, with no wait for a deadline, whether it names a client or none;
        /// once the move takes its mark back, a redial attaches. On a paused
        /// clock.
        #[tokio::test(start_paused = true)]
        async fn a_dial_of_a_session_a_move_holds_hears_path_busy_and_a_redial_attaches() {
            let (_cfg, _root, state) = note_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let _page = state
                .workspace
                .docs
                .attach(&workspace, "a.md", "win-0", None)
                .await
                .unwrap();
            let (crate::path_gate::doc_sessions::MoveWrite::Marked(io), Some(leaving)) = state
                .workspace
                .docs
                .test_write_for_move("a.md", &workspace, &state.self_writes)
                .await
            else {
                panic!("the move's write marks the session");
            };
            drop(io);
            let mut heard = Vec::new();
            for client in [Some("c1"), None] {
                let start = tokio::time::Instant::now();
                let mut socket = Route::upgraded_naming(&state, "a.md", client);
                let (texts, close) = socket.written_until_close().await;
                let frames: Vec<Value> = texts
                    .iter()
                    .map(|text| serde_json::from_str(text).expect("server frames are JSON"))
                    .collect();
                heard.push((client, frames, close, start.elapsed()));
            }
            leaving.settle(false);
            let mut redial = Route::upgraded(&state, "a.md");
            let redialed = (redial.next().await, redial.next().await);
            let busy = |client| {
                (
                    client,
                    vec![
                        serde_json::json!({"type": "hello", "caps": ["durable-ack", "lineage"]}),
                        serde_json::json!({"type": "error", "reason": "path-busy", "message": "path busy"}),
                    ],
                    Some((1008, "path-busy".to_string())),
                    Duration::ZERO,
                )
            };
            assert_eq!(
                (heard, redialed),
                (
                    vec![busy(Some("c1")), busy(None)],
                    ("hello".to_string(), "snapshot".to_string())
                ),
                "(per dial (its client, its frames, its close, the paused clock at its close), \
                 a redial once the mark is taken back)"
            );
        }

        /// One document socket of the route on `a.md`, over a [`Pipe`].
        pub(super) struct Route {
            page: mpsc::UnboundedSender<Message>,
            seen: mpsc::UnboundedReceiver<Seen>,
            ended: tokio::task::JoinHandle<()>,
        }

        impl Route {
            /// Open the socket over `state`, its transport taking `credit`
            /// frames, `first` sent by the page before the route reads
            /// anything, and `limit` its bound on an answer.
            fn open(
                state: &Arc<AppState>,
                credit: usize,
                first: Option<String>,
                limit: Duration,
            ) -> Self {
                let query = DocQuery {
                    h: None,
                    path: "a.md".to_string(),
                    w: "win-1".to_string(),
                    client: None,
                    base_sha256: None,
                    snapshot: None,
                    version: None,
                    epoch: None,
                    root: None,
                    draft_id: None,
                };
                Self::with_query(state, credit, first, query, limit)
            }

            /// Open the socket of a page that dials with `query`, over a
            /// transport that takes every frame, `limit` its bound on an
            /// answer.
            pub(super) fn dial(state: &Arc<AppState>, query: DocQuery, limit: Duration) -> Self {
                Self::with_query(state, TAKES_ALL, None, query, limit)
            }

            /// [`Route::open`], the page dialing with `query`.
            fn with_query(
                state: &Arc<AppState>,
                credit: usize,
                first: Option<String>,
                query: DocQuery,
                limit: Duration,
            ) -> Self {
                let (page, from_page) = mpsc::unbounded_channel();
                if let Some(frame) = first {
                    let _ = page.send(Message::text(frame));
                }
                let (told, seen) = mpsc::unbounded_channel();
                let pipe = Pipe::new(from_page, told, Arc::new(Semaphore::new(credit)));
                let workspace = state
                    .workspace
                    .test_workspace()
                    .expect("the state's workspace");
                let ended = tokio::spawn(doc_ws(
                    pipe,
                    Arc::clone(state),
                    Ok(workspace),
                    query,
                    limit,
                    state.workspace.gate.test_generation(),
                ));
                Self { page, seen, ended }
            }

            /// Send a frame of the page. A socket that has ended reads none.
            pub(super) fn send(&self, frame: String) {
                let _ = self.page.send(Message::text(frame));
            }

            /// What the transport saw next, [`named`]; `none` when nothing
            /// came within [`WAIT`] or the socket ended.
            pub(super) async fn next(&mut self) -> String {
                match tokio::time::timeout(WAIT, self.seen.recv()).await {
                    Ok(Some(seen)) => named(&seen),
                    _ => "none".to_string(),
                }
            }

            /// The instant the route read the page's next frame, when that is
            /// what the transport saw next.
            async fn read(&mut self) -> Option<Instant> {
                match tokio::time::timeout(WAIT, self.seen.recv()).await {
                    Ok(Some(Seen::Read(at))) => Some(at),
                    _ => None,
                }
            }

            /// How long after `read_at` the socket ended, when it ended by
            /// `read_at` + `limit` + [`SLACK`].
            async fn ended_after(&mut self, read_at: Instant, limit: Duration) -> Option<Duration> {
                tokio::time::timeout_at(read_at + limit + SLACK, &mut self.ended)
                    .await
                    .ok()?
                    .ok()?;
                Some(read_at.elapsed())
            }

            /// What the transport saw that no call took yet, [`named`].
            fn rest(&mut self) -> Vec<String> {
                std::iter::from_fn(|| self.seen.try_recv().ok())
                    .map(|seen| named(&seen))
                    .collect()
            }
        }

        /// A peer's attachment on `a.md` from `window`, and its frames.
        async fn peer(
            state: &AppState,
            window: &str,
        ) -> (DocAttachHandle, mpsc::UnboundedReceiver<String>) {
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the state's workspace");
            let mut handle = state
                .workspace
                .docs
                .attach(&workspace, "a.md", window, None)
                .await
                .expect("the peer attaches");
            let frames = handle.take_frames();
            (handle, frames)
        }

        /// The types of the frames `frames` holds now.
        fn queued(frames: &mut mpsc::UnboundedReceiver<String>) -> Vec<String> {
            std::iter::from_fn(|| frames.try_recv().ok())
                .map(|raw| frame_type(&raw))
                .collect()
        }

        /// The type of `frames`' next frame, or `none` within [`WAIT`].
        async fn next_queued(frames: &mut mpsc::UnboundedReceiver<String>) -> String {
            match tokio::time::timeout(WAIT, frames.recv()).await {
                Ok(Some(raw)) => frame_type(&raw),
                _ => "none".to_string(),
            }
        }

        /// A push of an `x` after the first `at` units of the text, at
        /// `version`.
        fn append(version: u64, at: u64) -> String {
            format!(
                r#"{{"type":"push","version":{version},"updates":[{{"clientID":"c1","changes":[{at},[0,"x"]]}}]}}"#
            )
        }

        /// A hold on the first publication of `a.md`'s record in a state's
        /// store, the record step of a first push: the stage says it is
        /// there, then waits until the hold is let go or dropped, within ten
        /// seconds.
        pub(super) struct StepHold {
            entered: std::sync::mpsc::Receiver<()>,
            release: std::sync::mpsc::Sender<()>,
            _observing: stages::Observing,
        }

        impl StepHold {
            pub(super) fn new(state: &AppState) -> Self {
                let workspace = state
                    .workspace
                    .test_workspace()
                    .expect("the state's workspace");
                let root = workspace
                    .editor_sessions()
                    .expect("the editor-session store")
                    .root()
                    .to_path_buf();
                let (entered_tx, entered) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let entered_tx = std::sync::Mutex::new(entered_tx);
                let released = std::sync::Mutex::new(released);
                let held = AtomicBool::new(false);
                let observing = stages::observe(move |at, named, reached| {
                    if at == root.as_path()
                        && reached == Stage::PublishStart
                        && named == RECORD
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
                Self {
                    entered,
                    release,
                    _observing: observing,
                }
            }

            /// Whether the step was reached within [`WAIT`]. It blocks the
            /// calling worker, so a test that asks runs on a multi-threaded
            /// runtime.
            pub(super) fn entered(&self) -> bool {
                tokio::task::block_in_place(|| self.entered.recv_timeout(WAIT).is_ok())
            }

            pub(super) fn release(&self) {
                let _ = self.release.send(());
            }
        }

        /// [`note_state`] with a shutdown the test trips, its document
        /// sockets' shutdown grace set to `grace`.
        fn stoppable_state(
            grace: Duration,
        ) -> (
            TempDir,
            TempDir,
            Arc<AppState>,
            tokio::sync::watch::Sender<bool>,
        ) {
            let cfg = TempDir::new().expect("temp config");
            let root = TempDir::new().expect("temp workspace");
            let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
            lib.register_workspace(root.path()).unwrap();
            let workspace = lib.open_workspace(root.path()).unwrap();
            workspace.write_text("a.md", "one note\n").unwrap();
            let mut state = crate::state::test_support::workspace_app_state(
                lib,
                root.path().to_path_buf(),
                workspace,
            );
            let (stop, stopped) = tokio::sync::watch::channel(false);
            state.shutdown_rx = stopped;
            crate::routes::test_set_editor_socket_grace(root.path(), grace);
            (cfg, root, Arc::new(state), stop)
        }

        /// While a push's step is held in the store the route reads no
        /// further frame of its page, and still forwards its session's
        /// frames: a peer's cursor reaches the transport, and the page's next
        /// frame is read only once the push's answer is written.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn no_frame_of_the_page_is_read_while_a_push_is_owed_and_the_sessions_frames_flow() {
            let (_cfg, _root, state) = note_state();
            let (peer, mut peer_frames) = peer(&state, "win-2").await;
            let mut route = Route::open(&state, TAKES_ALL, None, PUSH_ANSWER_LIMIT);
            let opened = (route.next().await, queued(&mut peer_frames));
            let hold = StepHold::new(&state);
            route.send(append(0, 9));
            let entered = hold.entered();
            route.send(r#"{"type":"cursor","anchor":1,"head":1}"#.to_string());
            peer.cursor(0, 0);
            let while_held = (
                route.next().await,
                route.next().await,
                queued(&mut peer_frames),
            );
            hold.release();
            let answered = (route.next().await, route.next().await, route.next().await);
            let peer_after = (
                next_queued(&mut peer_frames).await,
                next_queued(&mut peer_frames).await,
            );
            assert_eq!(
                (opened, entered, while_held, answered, peer_after),
                (
                    ("snapshot".to_string(), vec!["snapshot".to_string()]),
                    true,
                    ("read".to_string(), "cursor".to_string(), vec![]),
                    (
                        "updates".to_string(),
                        "push-ok".to_string(),
                        "read".to_string()
                    ),
                    ("updates".to_string(), "cursor".to_string()),
                ),
                "(the opening and the peer's, the step held, while it is held (the push read, \
                 the peer's cursor written, what the peer heard), once it is let go, what the \
                 peer heard then)"
            );
        }

        /// A push that commits while the transport takes nothing, a peer's
        /// frames standing ahead of its answer in the outbox: the socket is
        /// dropped by the bound, with no close frame, and the push stays
        /// committed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_committed_push_whose_answer_the_transport_never_takes_is_dropped_by_the_bound() {
            let (_cfg, _root, state) = note_state();
            state.workspace.docs.test_set_push_deadline(PUSH_DEADLINE);
            let (peer, _peer_frames) = peer(&state, "win-2").await;
            let hold = StepHold::new(&state);
            // The push is the first thing the route reads, before it writes.
            let mut route = Route::open(&state, 0, Some(append(0, 9)), LIMIT);
            let read_at = route.read().await.expect("the route reads the push");
            let entered = hold.entered();
            peer.cursor(1, 1);
            peer.cursor(2, 2);
            hold.release();
            let ended = route.ended_after(read_at, LIMIT).await;
            let text = state
                .workspace
                .docs
                .get("a.md")
                .map(|session| session.http_read_view().content);
            assert_eq!(
                (
                    entered,
                    ended.map(|after| after >= LIMIT),
                    route.rest(),
                    text.as_deref()
                ),
                (true, Some(true), vec![], Some("one note\nx")),
                "(the step held, the socket ended by its bound and not before, what the \
                 transport took, the session's text): {ended:?}"
            );
        }

        /// A refused push whose error frame the transport does not take: the
        /// socket is dropped by the bound, and its close is never sent.
        #[tokio::test]
        async fn a_refused_push_whose_error_frame_cannot_be_written_is_dropped_by_the_bound() {
            let (_cfg, _root, state) = note_state();
            let mut route = Route::open(&state, 1, None, LIMIT);
            let opened = route.next().await;
            route.send(format!(
                r#"{{"type":"push","version":0,"epoch":"{ANOTHER_EPOCH}","updates":{APPEND_X}}}"#
            ));
            let read_at = route.read().await.expect("the route reads the push");
            let ended = route.ended_after(read_at, LIMIT).await;
            assert_eq!(
                (opened, ended.map(|after| after >= LIMIT), route.rest()),
                ("snapshot".to_string(), Some(true), vec![]),
                "(the opening, the socket ended by its bound and not before, what the \
                 transport took after): {ended:?}"
            );
        }

        /// A transport that takes the registration's frames and then nothing:
        /// the answer stands behind them in the outbox, so the bound stays
        /// armed and drops the socket. The push names a version the session
        /// is not at, so its answer is one frame, `push-stale`, as the
        /// registration's is one, the snapshot.
        #[tokio::test]
        async fn a_transport_that_takes_only_the_registrations_frames_is_dropped_by_the_bound() {
            let (_cfg, _root, state) = note_state();
            let mut route = Route::open(&state, 1, None, LIMIT);
            let opened = route.next().await;
            route.send(append(5, 9));
            let read_at = route.read().await.expect("the route reads the push");
            let ended = route.ended_after(read_at, LIMIT).await;
            assert_eq!(
                (opened, ended.map(|after| after >= LIMIT), route.rest()),
                ("snapshot".to_string(), Some(true), vec![]),
                "(the opening, the socket ended by its bound and not before, what the \
                 transport took after): {ended:?}"
            );
        }

        /// A frame ahead of the answer whose write blocks while the push is
        /// owed: the write is bounded, and the socket is dropped by the bound.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_frame_whose_write_blocks_while_an_answer_is_owed_is_dropped_by_the_bound() {
            let (_cfg, _root, state) = note_state();
            state.workspace.docs.test_set_push_deadline(PUSH_DEADLINE);
            let (peer, _peer_frames) = peer(&state, "win-2").await;
            let mut route = Route::open(&state, 1, None, LIMIT);
            let opened = route.next().await;
            let hold = StepHold::new(&state);
            route.send(append(0, 9));
            let read_at = route.read().await.expect("the route reads the push");
            let entered = hold.entered();
            peer.cursor(1, 1);
            let ended = route.ended_after(read_at, LIMIT).await;
            assert_eq!(
                (
                    opened,
                    entered,
                    ended.map(|after| after >= LIMIT),
                    route.rest()
                ),
                ("snapshot".to_string(), true, Some(true), vec![]),
                "(the opening, the step held, the socket ended by its bound and not before, \
                 what the transport took after): {ended:?}"
            );
        }

        /// The push's answer reaches the transport before the route takes
        /// the push's result: nothing is owed then, so the socket stays open
        /// past the bound and reads the next push.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_answer_written_before_its_result_arrives_leaves_nothing_owed() {
            let (_cfg, _root, state) = note_state();
            let mut route = Route::open(&state, TAKES_ALL, None, LIMIT);
            let opened = route.next().await;
            let session = state
                .workspace
                .docs
                .get("a.md")
                .expect("the route's session");
            let (entered_tx, entered) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            // The push returns only once the test has seen its answer taken.
            session.test_on_next_push_release(move |_| {
                let _ = entered_tx.send(());
                tokio::task::block_in_place(|| {
                    let _ = released.recv_timeout(Duration::from_secs(10));
                });
            });
            route.send(append(0, 9));
            let answered = (route.next().await, route.next().await, route.next().await);
            let held = tokio::task::block_in_place(|| entered.recv_timeout(WAIT).is_ok());
            let _ = release.send(());
            tokio::time::sleep(LIMIT + Duration::from_millis(200)).await;
            let open = !route.ended.is_finished();
            route.send(append(1, 10));
            let next = (route.next().await, route.next().await, route.next().await);
            assert_eq!(
                (opened, answered, held, open, next),
                (
                    "snapshot".to_string(),
                    (
                        "read".to_string(),
                        "updates".to_string(),
                        "push-ok".to_string()
                    ),
                    true,
                    true,
                    (
                        "read".to_string(),
                        "updates".to_string(),
                        "push-ok".to_string()
                    ),
                ),
                "(the opening, the push's answer, its result held meanwhile, the socket open \
                 past the bound, the next push)"
            );
        }

        /// A push answered in time over a transport that takes every frame
        /// leaves the socket open past the bound, and the next push is read
        /// and answered.
        #[tokio::test]
        async fn a_push_answered_in_time_leaves_the_socket_open_and_the_next_push_is_read() {
            let (_cfg, _root, state) = note_state();
            let mut route = Route::open(&state, TAKES_ALL, None, LIMIT);
            let opened = route.next().await;
            route.send(append(0, 9));
            let answered = (route.next().await, route.next().await, route.next().await);
            tokio::time::sleep(LIMIT + Duration::from_millis(200)).await;
            let open = !route.ended.is_finished();
            route.send(append(1, 10));
            let next = (route.next().await, route.next().await, route.next().await);
            assert_eq!(
                (opened, answered, open, next),
                (
                    "snapshot".to_string(),
                    (
                        "read".to_string(),
                        "updates".to_string(),
                        "push-ok".to_string()
                    ),
                    true,
                    (
                        "read".to_string(),
                        "updates".to_string(),
                        "push-ok".to_string()
                    ),
                ),
                "(the opening, the first push's answer, the socket open past the bound, the \
                 next push)"
            );
        }

        /// A shutdown that begins while a push is owed: the push's answer is
        /// written as the socket forwards its session's frames, and the
        /// shutdown then ends the socket as it does with nothing owed, the
        /// text's state and the close once its grace ends.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_shutdown_that_begins_while_an_answer_is_owed_still_writes_the_answer_first() {
            let (_cfg, _root, state, stop) = stoppable_state(Duration::from_millis(300));
            let mut route = Route::open(&state, TAKES_ALL, None, LIMIT);
            let opened = route.next().await;
            let hold = StepHold::new(&state);
            route.send(append(0, 9));
            let read_at = route.read().await.expect("the route reads the push");
            let entered = hold.entered();
            stop.send_replace(true);
            hold.release();
            let ended = route.ended_after(read_at, LIMIT).await.is_some();
            assert_eq!(
                (opened, entered, ended, route.rest()),
                (
                    "snapshot".to_string(),
                    true,
                    true,
                    vec![
                        "updates".to_string(),
                        "push-ok".to_string(),
                        "flush".to_string(),
                        "close 1001".to_string()
                    ]
                ),
                "(the opening, the step held, the socket ended, what the transport took)"
            );
        }

        /// A shutdown that begins while a push is owed, its transport taking
        /// nothing more: the shutdown's own frames are bounded by the answer's
        /// bound too, so the socket is dropped by it with no close frame,
        /// though the shutdown's grace ended before it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_shutdown_that_begins_while_an_answer_is_owed_is_bounded_by_it() {
            let (_cfg, _root, state, stop) = stoppable_state(Duration::from_millis(200));
            let mut route = Route::open(&state, 1, None, LIMIT);
            let opened = route.next().await;
            let hold = StepHold::new(&state);
            route.send(append(0, 9));
            let read_at = route.read().await.expect("the route reads the push");
            let entered = hold.entered();
            stop.send_replace(true);
            let ended = route.ended_after(read_at, LIMIT).await;
            assert_eq!(
                (
                    opened,
                    entered,
                    ended.map(|after| after >= LIMIT),
                    route.rest()
                ),
                ("snapshot".to_string(), true, Some(true), vec![]),
                "(the opening, the step held, the socket ended by its bound and not before, \
                 what the transport took after): {ended:?}"
            );
        }

        /// The next thing the transport saw, as [`named`], with an error
        /// frame's reason; `none` when nothing came within [`WAIT`].
        pub(super) async fn next_with_reason(route: &mut Route) -> String {
            match tokio::time::timeout(WAIT, route.seen.recv()).await {
                Ok(Some(Seen::Wrote(Message::Text(text)))) => {
                    let frame: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                    match frame["reason"].as_str() {
                        Some(reason) => format!("{} {reason}", frame_type(text.as_str())),
                        None => frame_type(text.as_str()),
                    }
                }
                Ok(Some(seen)) => named(&seen),
                _ => "none".to_string(),
            }
        }

        /// Count every stage reached in `state`'s record store.
        fn store_reaches(
            state: &AppState,
        ) -> (stages::Observing, Arc<std::sync::atomic::AtomicUsize>) {
            let root = state
                .workspace
                .test_workspace()
                .expect("the state's workspace")
                .editor_sessions()
                .expect("the editor-session store")
                .root()
                .to_path_buf();
            let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&reached);
            let observing = stages::observe(move |at, _, _| {
                if at == root.as_path() {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            });
            (observing, reached)
        }

        /// A push whose task starts once its deadline, counted from the read
        /// of its frame, has passed: nothing of it reaches the store, no
        /// `updates` and no `push-ok` go out, and the page gets the refusal
        /// of a missed deadline, `not-recorded`, and the close.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_push_whose_task_starts_past_its_deadline_writes_nothing_and_is_refused() {
            let (_cfg, root, state) = note_state();
            state.workspace.docs.test_set_push_deadline(PUSH_DEADLINE);
            let (read, release) = test_wait_before_next_push_task(root.path());
            let mut route = Route::open(&state, TAKES_ALL, None, PUSH_ANSWER_LIMIT);
            let opened = route.next().await;
            let (counting, reached) = store_reaches(&state);
            route.send(append(0, 9));
            tokio::time::timeout(WAIT, read).await.unwrap().unwrap();
            tokio::time::sleep(PUSH_DEADLINE + Duration::from_millis(200)).await;
            release.send(()).unwrap();
            let answered = (
                route.next().await,
                next_with_reason(&mut route).await,
                route.next().await,
            );
            let ended = tokio::time::timeout(WAIT, &mut route.ended).await.is_ok();
            drop(counting);
            let text = state
                .workspace
                .docs
                .get("a.md")
                .map(|session| session.http_read_view().content);
            assert_eq!(
                (
                    opened,
                    answered,
                    ended,
                    reached.load(Ordering::SeqCst),
                    text.as_deref()
                ),
                (
                    "snapshot".to_string(),
                    (
                        "read".to_string(),
                        "error not-recorded".to_string(),
                        "close 1008".to_string()
                    ),
                    true,
                    0,
                    Some("one note\n")
                ),
                "(the opening, what the transport saw, the socket ended, the stages reached \
                 in the store, the session's text)"
            );
        }

        /// A push-ok owed by `by`, 200 ms from now, whose write is pending,
        /// the transport taking nothing, then left unpolled until `late` past
        /// the bound, when the transport is given credit: what the write
        /// answers once polled again, whether its first poll was pending, and
        /// what the transport took.
        async fn write_given_credit_past_its_bound(late: Duration) -> (bool, Wrote, Vec<String>) {
            let (_page, from_page) = mpsc::unbounded_channel();
            let (told, mut seen) = mpsc::unbounded_channel();
            let credit = Arc::new(Semaphore::new(0));
            let mut pipe = Pipe::new(from_page, told, Arc::clone(&credit));
            let by = Instant::now() + Duration::from_millis(200);
            let mut owed = Some(Owed {
                by,
                answer: Answer::At(1),
            });
            let ok = Message::text(r#"{"type":"push-ok","version":1}"#);
            let mut writing = Box::pin(write(&mut pipe, ok, &mut owed, 0));
            let pending = futures::poll!(writing.as_mut()).is_pending();
            tokio::time::sleep_until(by + late).await;
            credit.add_permits(1);
            let wrote = tokio::time::timeout(WAIT, writing)
                .await
                .expect("the write ends");
            let took = std::iter::from_fn(|| seen.try_recv().ok())
                .map(|seen| named(&seen))
                .collect();
            (pending, wrote, took)
        }

        /// A push-ok whose transport takes nothing until 40 ms past its
        /// bound, the write not polled meanwhile: it is not handed to the
        /// transport, and the write answers the bound's expiry.
        #[tokio::test]
        async fn a_frame_whose_transport_turns_ready_past_its_bound_is_not_sent() {
            assert_eq!(
                write_given_credit_past_its_bound(Duration::from_millis(40)).await,
                (true, Wrote::Expired, vec![]),
                "(the first poll pending, what the write answers, what the transport took)"
            );
        }

        /// A push-ok whose transport turns ready at the very poll its bound
        /// expires at: the bound wins, and nothing is sent.
        #[tokio::test]
        async fn a_frame_whose_transport_turns_ready_as_its_bound_expires_is_not_sent() {
            assert_eq!(
                write_given_credit_past_its_bound(Duration::ZERO).await,
                (true, Wrote::Expired, vec![]),
                "(the first poll pending, what the write answers, what the transport took)"
            );
        }

        /// A refused push's answer whose transport has `credit` frames past
        /// the snapshot, on a runtime of one thread the test holds past the
        /// bound once the refusal's write waits, then gives two more frames
        /// of credit: what the transport took after the push's read, and
        /// whether the socket ended.
        async fn refusal_given_credit_past_its_bound(credit: usize) -> (Vec<String>, bool) {
            const SHORT: Duration = Duration::from_millis(200);
            let (_cfg, _root, state) = note_state();
            let (page, from_page) = mpsc::unbounded_channel();
            let (told, seen) = mpsc::unbounded_channel();
            let taking = Arc::new(Semaphore::new(1 + credit));
            let pipe = Pipe::new(from_page, told, Arc::clone(&taking));
            let query = DocQuery {
                h: None,
                path: "a.md".to_string(),
                w: "win-1".to_string(),
                client: None,
                base_sha256: None,
                snapshot: None,
                version: None,
                epoch: None,
                root: None,
                draft_id: None,
            };
            let workspace = state
                .workspace
                .test_workspace()
                .expect("the state's workspace");
            let ended = tokio::spawn(doc_ws(
                pipe,
                Arc::clone(&state),
                Ok(workspace),
                query,
                SHORT,
                state.workspace.gate.test_generation(),
            ));
            let mut route = Route { page, seen, ended };
            let opened = route.next().await;
            route.send(format!(
                r#"{{"type":"push","version":0,"epoch":"{ANOTHER_EPOCH}","updates":{APPEND_X}}}"#
            ));
            let read_at = route.read().await.expect("the route reads the push");
            // The refused push's answer is written and waits for credit.
            tokio::time::sleep(Duration::from_millis(50)).await;
            // No task of this runtime runs until the bound has passed.
            std::thread::sleep((read_at + SHORT + Duration::from_millis(100)) - Instant::now());
            taking.add_permits(2);
            let ended = tokio::time::timeout(WAIT, &mut route.ended).await.is_ok();
            assert_eq!(opened, "snapshot", "the opening");
            (route.rest(), ended)
        }

        /// A refused push's `error` frame whose transport turns ready only
        /// past the bound is not sent, nor is its close.
        #[tokio::test]
        async fn a_refusals_error_frame_ready_only_past_its_bound_is_not_sent() {
            assert_eq!(
                refusal_given_credit_past_its_bound(0).await,
                (vec![], true),
                "(what the transport took after the push's read, the socket ended)"
            );
        }

        /// A refused push's close whose transport turns ready only past the
        /// bound, its `error` frame taken before it: the close is not sent.
        #[tokio::test]
        async fn a_refusals_close_ready_only_past_its_bound_is_not_sent() {
            assert_eq!(
                refusal_given_credit_past_its_bound(1).await,
                (vec!["error".to_string()], true),
                "(what the transport took after the push's read, the socket ended)"
            );
        }

        /// Leave a read pending, then wake both the client input and the
        /// terminal item before the next poll of the socket pump.
        #[tokio::test]
        async fn a_pending_socket_read_stops_polling_on_supersession() {
            let (_cfg, _root, state) = note_state();
            let (page, from_page) = mpsc::unbounded_channel();
            let (told, mut seen) = mpsc::unbounded_channel();
            let pipe = Pipe::new(from_page, told, Arc::new(Semaphore::new(TAKES_ALL)));
            let query =
                serde_json::from_str(r#"{"path":"a.md","w":"win-1","client":"c"}"#).unwrap();
            let mut pump = Box::pin(schedule_ws(pipe, Arc::clone(&state), query));
            for expected in ["hello", "snapshot"] {
                tokio::select! {
                    biased;
                    () = &mut pump => panic!("pump ended before {expected}"),
                    event = seen.recv() => assert_eq!(named(&event.unwrap()), expected),
                    () = tokio::time::sleep(WAIT) => panic!("no {expected}"),
                }
            }
            assert!(futures::poll!(pump.as_mut()).is_pending());
            let workspace = state.workspace.test_workspace().unwrap();
            let _replacement = state
                .workspace
                .docs
                .attach_wire(&workspace, "a.md", "win-2", None, Some("c"), None, false)
                .await
                .unwrap();
            page.send(Message::Close(None)).unwrap();
            tokio::time::timeout(WAIT, pump).await.unwrap();
            let remaining: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok())
                .map(|event| named(&event))
                .collect();
            assert_eq!(remaining, ["error", "close 1008"]);
        }

        /// A real client stops reading at the first close. This transport
        /// counts every send, including any attempted second close, while a
        /// committed push still awaits delivery.
        #[tokio::test]
        async fn a_terminal_item_follows_the_owed_echo_and_ok_and_closes_exactly_once() {
            for reason in ["superseded", "wrong-epoch"] {
                let (_cfg, _root, state) = note_state();
                let (_peer, mut frames) = peer(&state, "peer").await;
                let opening: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
                let epoch = epoch_of(&opening);
                let (page, from_page) = mpsc::unbounded_channel();
                let (told, seen) = mpsc::unbounded_channel();
                let taking = Arc::new(Semaphore::new(2));
                let pipe = Pipe::new(from_page, told, Arc::clone(&taking));
                let query =
                    serde_json::from_str(r#"{"path":"a.md","w":"win-1","client":"c"}"#).unwrap();
                let ended = tokio::spawn(schedule_ws(pipe, Arc::clone(&state), query));
                let mut route = Route { page, seen, ended };
                assert_eq!(route.next().await, "hello");
                assert_eq!(route.next().await, "snapshot");
                let push = serde_json::json!({
                    "type":"push", "version":0, "epoch":epoch,
                    "updates":[{"clientID":"c","seq":1,"changes":[9,[0,"x"]]}],
                });
                route.send(push.to_string());
                assert_eq!(route.next().await, "read");
                assert_eq!(next_queued(&mut frames).await, "updates");

                let workspace = state.workspace.test_workspace().unwrap();
                let (client, resume) = if reason == "superseded" {
                    ("c", None)
                } else {
                    (
                        "other",
                        Some(Resume {
                            version: 2,
                            epoch: Some(&epoch),
                        }),
                    )
                };
                let _replacement = state
                    .workspace
                    .docs
                    .attach_wire(
                        &workspace,
                        "a.md",
                        "win-2",
                        resume,
                        Some(client),
                        Some(&"0".repeat(64)),
                        false,
                    )
                    .await
                    .unwrap();
                // Once ended, the old socket must not take another input,
                // even one that would normally generate its own refusal.
                route.send("malformed".into());
                taking.add_permits(TAKES_ALL);
                assert_eq!(route.next().await, "updates");
                assert_eq!(route.next().await, "push-ok");
                assert_eq!(
                    next_with_reason(&mut route).await,
                    format!("error {reason}")
                );
                assert_eq!(route.next().await, "close 1008");
                tokio::time::timeout(WAIT, &mut route.ended)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(route.rest(), Vec::<String>::new(), "{reason}");
            }
        }

        /// A socket whose task is cancelled while its push's step is held in
        /// the store cancels nothing of the push: once the step lands, the
        /// push commits and a peer hears its update.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_push_whose_step_has_begun_outlives_its_cancelled_socket() {
            let (_cfg, _root, state) = note_state();
            let (_peer, mut peer_frames) = peer(&state, "win-2").await;
            let mut route = Route::open(&state, TAKES_ALL, None, PUSH_ANSWER_LIMIT);
            let opened = (route.next().await, queued(&mut peer_frames));
            let hold = StepHold::new(&state);
            route.send(append(0, 9));
            let entered = hold.entered();
            route.ended.abort();
            let cancelled = tokio::time::timeout(WAIT, &mut route.ended)
                .await
                .is_ok_and(|ended| ended.is_err_and(|error| error.is_cancelled()));
            hold.release();
            let heard = next_queued(&mut peer_frames).await;
            let text = state
                .workspace
                .docs
                .get("a.md")
                .map(|session| session.http_read_view().content);
            assert_eq!(
                (opened, entered, cancelled, heard, text.as_deref()),
                (
                    ("snapshot".to_string(), vec!["snapshot".to_string()]),
                    true,
                    true,
                    "updates".to_string(),
                    Some("one note\nx")
                ),
                "(the opening and the peer's, the step held, the socket's task cancelled, \
                 what the peer heard once the step was let go, the session's text)"
            );
        }
    }

    fn enc(frame: &ServerFrame) -> String {
        serde_json::to_string(frame).expect("serialize server frame")
    }

    fn fixture(files: &[(&str, &str)]) -> (TempDir, TempDir, Arc<Workspace>, Arc<DocRegistry>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        for (path, content) in files {
            let abs = root.path().join(path);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(abs, content).unwrap();
        }
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, workspace, Arc::new(DocRegistry::new()))
    }

    /// A scripted collab client over the same attach-handle surface the
    /// ws pump drives. Frames are enqueued synchronously inside the
    /// `attach`/`push` calls, so a drain right after a call observes
    /// exactly what a socket would; the fold mirrors what the SPA does
    /// through `receiveUpdates`.
    struct FakeClient {
        handle: DocAttachHandle,
        workspace: Arc<Workspace>,
        frames: mpsc::UnboundedReceiver<String>,
        id: &'static str,
        doc: String,
        len16: u64,
        version: u64,
    }

    impl FakeClient {
        /// `resume`: `Some((version, text))` models a `?version=`
        /// reconnect of a client whose confirmed state is `text`, naming the
        /// session object that holds the path, as a client that confirmed
        /// that version with it does.
        async fn attach(
            registry: &Arc<DocRegistry>,
            workspace: &Arc<Workspace>,
            path: &str,
            w: &str,
            id: &'static str,
            resume: Option<(u64, &str)>,
        ) -> Self {
            let epoch = registry
                .get(path)
                .map(|session| session.epoch().to_string());
            let mut handle = registry
                .attach(
                    workspace,
                    path,
                    w,
                    resume.map(|(version, _)| Resume {
                        version,
                        epoch: epoch.as_deref(),
                    }),
                )
                .await
                .expect("attach");
            let frames = handle.take_frames();
            let (version, doc) = match resume {
                Some((v, text)) => (v, text.to_string()),
                None => (0, String::new()),
            };
            let len16 = utf16_len(&doc);
            FakeClient {
                handle,
                workspace: Arc::clone(workspace),
                frames,
                id,
                doc,
                len16,
                version,
            }
        }

        /// Drain every queued frame, folding `snapshot`/`updates` into
        /// the local doc; returns the raw frames for shape asserts.
        fn drain(&mut self) -> Vec<Value> {
            let mut out = Vec::new();
            while let Ok(raw) = self.frames.try_recv() {
                let v: Value = serde_json::from_str(&raw).expect("frame json");
                match v["type"].as_str().expect("frame type") {
                    "snapshot" => {
                        self.doc = v["doc"].as_str().unwrap().to_string();
                        self.len16 = utf16_len(&self.doc);
                        self.version = v["version"].as_u64().unwrap();
                    }
                    "updates" => {
                        // Strict per-socket order: every broadcast's base
                        // version matches this client's confirmed version,
                        // gaplessly.
                        assert_eq!(
                            v["version"].as_u64().unwrap(),
                            self.version,
                            "updates base must match the confirmed version"
                        );
                        let updates: Vec<UpdateJson> =
                            serde_json::from_value(v["updates"].clone()).unwrap();
                        self.version += updates.len() as u64;
                        let applied = apply_all(&self.doc, self.len16, &updates).expect("apply");
                        self.doc = applied.text;
                        self.len16 = applied.len16;
                    }
                    _ => {}
                }
                out.push(v);
            }
            out
        }

        /// Compose the whole-doc edit confirmed -> `target` and push it
        /// at the confirmed version: what a client whose latest intent
        /// is `target` does, both first-try and after a stale rebase.
        async fn push_to(&mut self, target: &str) -> Result<u64, PushError> {
            let changes = replace_diff(&self.doc, target);
            self.handle
                .push(
                    Ok(&self.workspace),
                    self.version,
                    None,
                    vec![UpdateJson {
                        client_id: self.id.to_string(),
                        changes,
                    }],
                )
                .await
        }
    }

    fn types(frames: &[Value]) -> Vec<&str> {
        frames.iter().map(|v| v["type"].as_str().unwrap()).collect()
    }

    #[tokio::test]
    async fn two_fake_clients_converge_through_a_stale_collision() {
        let (_cfg, _root, workspace, registry) = fixture(&[("notes/a.md", "base\n")]);
        let mut a = FakeClient::attach(
            &registry,
            &workspace,
            "notes/a.md",
            "win-a",
            "client-a",
            None,
        )
        .await;
        let mut b = FakeClient::attach(
            &registry,
            &workspace,
            "notes/a.md",
            "win-b",
            "client-b",
            None,
        )
        .await;
        assert_eq!(types(&a.drain()), ["snapshot"]);
        assert_eq!(types(&b.drain()), ["snapshot"]);
        assert_eq!(a.doc, "base\n");

        // A lands first; B composes against the same base version, a
        // deliberate stale collision. Multibyte content on A's side
        // exercises the UTF-16 path through the whole stack.
        a.push_to("base\nalpha é🙂\n").await.unwrap();
        b.push_to("Base\n").await.unwrap();

        // Sender confirmation order: own echo, then push-ok.
        assert_eq!(types(&a.drain()), ["updates", "push-ok"]);
        // The collider: the missed broadcast is already in flight on the
        // same socket, then the stale verdict naming the current version.
        let fb = b.drain();
        assert_eq!(types(&fb), ["updates", "push-stale"]);
        assert_eq!(fb[1]["version"].as_u64(), Some(1));
        assert_eq!(b.doc, "base\nalpha é🙂\n");

        // Rebase: recompose the intent on the caught-up text, re-push.
        b.push_to("Base\nalpha é🙂\n").await.unwrap();
        assert_eq!(types(&b.drain()), ["updates", "push-ok"]);
        assert_eq!(types(&a.drain()), ["updates"]);

        assert_eq!(a.doc, b.doc);
        assert_eq!(a.version, b.version);
        assert_eq!(a.doc, "Base\nalpha é🙂\n");
        let (authority, _) = a.handle.session().authority_view();
        assert_eq!(authority, a.doc, "clients and authority converge");
    }

    #[tokio::test]
    async fn current_version_resume_gets_flush_state_promptly() {
        // The SPA counts a dial FAILED when no frame arrives inside its
        // attach timeout, INCLUDING a `?version=` resume with nothing to
        // catch up on. An accepted attach must never be silent: the
        // nothing-to-send path answers with at least the flush-state
        // frame, or healthy sockets would cycle every timeout.
        let (_cfg, _root, workspace, registry) = fixture(&[("a.md", "hi")]);
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        a.push_to("hi there").await.unwrap();
        a.drain();
        assert_eq!(a.version, 1);

        // Fully-current resume: no snapshot (delta path), no updates to
        // send, but never zero frames.
        let mut b = FakeClient::attach(
            &registry,
            &workspace,
            "a.md",
            "win-b",
            "client-b",
            Some((1, "hi there")),
        )
        .await;
        let fb = b.drain();
        assert!(!fb.is_empty(), "an accepted attach must answer promptly");
        let t = types(&fb);
        assert!(t.contains(&"flush"), "flush state is the minimum: {t:?}");
        assert!(
            !t.contains(&"snapshot"),
            "resume takes the delta path: {t:?}"
        );

        // Behind-by-one resume: incremental catch-up plus flush state,
        // still no snapshot; the fold lands on the current text.
        let mut c = FakeClient::attach(
            &registry,
            &workspace,
            "a.md",
            "win-c",
            "client-c",
            Some((0, "hi")),
        )
        .await;
        let fc = c.drain();
        let t = types(&fc);
        assert!(t.contains(&"updates") && t.contains(&"flush"), "{t:?}");
        assert!(!t.contains(&"snapshot"), "{t:?}");
        assert_eq!(c.doc, "hi there");
        assert_eq!(c.version, 1);
    }

    #[tokio::test]
    async fn reserved_client_id_push_rejects_with_the_pinned_reason() {
        let (_cfg, _root, workspace, registry) = fixture(&[("a.md", "hi")]);
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        let changes = replace_diff("hi", "hi!");
        let err = a
            .handle
            .push(
                Ok(&workspace),
                0,
                None,
                vec![UpdateJson {
                    client_id: "$disk".into(),
                    changes,
                }],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PushError::ReservedClientId(_)), "{err:?}");
        assert_eq!(push_error_reason(&err), "reserved-client-id");
    }

    #[tokio::test]
    async fn close_all_fans_closed_then_drops_the_outbox() {
        // Storage-reset teardown as the pump sees it: `closed` is the
        // final frame on the outbox, then the channel disconnects,
        // which is the pump's break-and-close path.
        let (_cfg, _root, workspace, registry) = fixture(&[("a.md", "hi")]);
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        registry
            .close_all("reset", Some(&workspace), &SelfWrites::new())
            .await;
        let frames = a.drain();
        let t = types(&frames);
        assert_eq!(t.last(), Some(&"closed"));
        assert_eq!(frames.last().unwrap()["reason"].as_str(), Some("reset"));
        assert!(matches!(
            a.frames.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn reconcile_merges_external_write_and_ignores_own_flush_echo() {
        let (_cfg, root, workspace, registry) = fixture(&[("a.md", "one\n")]);
        let self_writes = SelfWrites::new();
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        let session = a.handle.session().clone();

        // Own-flush echo: push an edit, flush it, then feed the
        // resulting watcher event back in. The disk token matches the
        // session token, so nothing fans.
        a.push_to("two\n").await.unwrap();
        a.drain();
        flush_session(&session, &workspace, &self_writes).await;
        a.drain();
        registry
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        assert!(a.drain().is_empty(), "own flush echo must not fan");

        // External write: merged in as a `$disk` update, token adopted,
        // client text converges on the disk content with NO banner path.
        std::fs::write(root.path().join("a.md"), "two\nagent line\n").unwrap();
        registry
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Modified,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        let frames = a.drain();
        let updates: Vec<&Value> = frames.iter().filter(|f| f["type"] == "updates").collect();
        assert_eq!(updates.len(), 1, "{frames:?}");
        assert_eq!(updates[0]["updates"][0]["clientID"], "$disk");
        assert_eq!(a.doc, "two\nagent line\n");
        assert_eq!(session.authority_view().0, "two\nagent line\n");
    }

    #[tokio::test]
    async fn reconcile_removed_stops_flush_and_takes_no_edit() {
        let (_cfg, root, workspace, registry) = fixture(&[("a.md", "one\n")]);
        let self_writes = SelfWrites::new();
        let mut a =
            FakeClient::attach(&registry, &workspace, "a.md", "win-a", "client-a", None).await;
        a.drain();
        let session = a.handle.session().clone();

        // Delete the file while the session is clean. Dirty deletion
        // is a conflict and is covered in doc_sessions.
        std::fs::remove_file(root.path().join("a.md")).unwrap();
        registry
            .reconcile_event(
                &workspace,
                WatchEvent::file(
                    WatchKind::Removed,
                    "a.md",
                    chan_workspace::WorkspaceGeneration::default(),
                ),
            )
            .await;
        // Absence corroborates across two observations before the
        // removal fans.
        session.test_backdate_pending_removal();
        registry.reconcile_pending(&workspace).await;
        let frames = a.drain();
        assert!(types(&frames).contains(&"removed"), "{frames:?}");
        assert_eq!(session.token(), None);

        // Removed stopped the debounce clock: a flush pass must NOT
        // resurrect a deliberate delete.
        flush_session(&session, &workspace, &self_writes).await;
        assert!(
            !root.path().join("a.md").exists(),
            "delete must not be resurrected"
        );

        // Nor does the next client edit: the removed session refuses it by
        // name, and no flush writes the file again.
        let err = a.push_to("three\n").await.unwrap_err();
        assert!(matches!(err, PushError::Removed), "{err:?}");
        assert_eq!(push_error_reason(&err), "removed");
        flush_session(&session, &workspace, &self_writes).await;
        assert!(
            !root.path().join("a.md").exists(),
            "an edit does not bring the file back"
        );
        assert!(session.is_removed());
    }

    // ---- client -> server ----------------------------------------------

    #[test]
    fn client_push_decodes_the_pinned_shape() {
        // { type: "push", version, updates: [{clientID, changes}] }. The
        // `clientID` casing is CodeMirror's `Update.clientID`; a Rust-side
        // rename would break every SPA push with a green build, so pin the
        // decode.
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"push","version":7,"updates":[
                {"clientID":"a-1","changes":[1,[0,"x"],3]},
                {"clientID":"a-1","changes":[[5]]}
            ]}"#,
        )
        .unwrap();
        match frame {
            ClientFrame::Push {
                version,
                epoch,
                updates,
            } => {
                assert_eq!(version, 7);
                assert_eq!(epoch, None, "a push that names no object decodes");
                assert_eq!(updates.len(), 2);
                assert_eq!(updates[0].client_id, "a-1");
                assert_eq!(
                    serde_json::to_value(&updates[0].changes).unwrap(),
                    serde_json::json!([1, [0, "x"], 3])
                );
                assert_eq!(
                    serde_json::to_value(&updates[1].changes).unwrap(),
                    serde_json::json!([[5]])
                );
            }
            other => panic!("expected Push, got {other:?}"),
        }
    }

    #[test]
    fn client_push_rejects_malformed_changes_grammar() {
        // `changes` deserializes through the ChangeSetJson grammar
        // (doc_sessions::changes), so a section that is not a bare
        // retain, `[del]`, or `[del, lines...]` fails the WHOLE frame
        // decode: the route answers `error` + close without the session
        // ever seeing the push.
        for bad in [
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[true]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[["x"]]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[[1,2]]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":{"del":1}}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientID":"a","changes":[-1]}]}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientFrame>(bad).is_err(),
                "must reject: {bad}"
            );
        }
    }

    #[test]
    fn client_push_requires_the_client_id_casing() {
        // snake_case / lowercase spellings are NOT the contract; reject
        // them so a drifted client fails loudly instead of pushing
        // anonymous updates.
        for bad in [
            r#"{"type":"push","version":0,"updates":[{"client_id":"a","changes":[]}]}"#,
            r#"{"type":"push","version":0,"updates":[{"clientid":"a","changes":[]}]}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientFrame>(bad).is_err(),
                "must reject: {bad}"
            );
        }
    }

    #[test]
    fn client_push_tolerates_and_drops_effects() {
        // CM's `Update.toJSON()` may carry `effects`; the contract
        // tolerates the field on input and never rebroadcasts it.
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"push","version":1,"updates":[{"clientID":"a","changes":[[0,"hi"]],"effects":["e"]}]}"#,
        )
        .unwrap();
        let ClientFrame::Push {
            version, updates, ..
        } = frame
        else {
            panic!("expected Push");
        };
        let echo = enc(&ServerFrame::Updates {
            version,
            epoch: "e".into(),
            updates,
        });
        assert!(!echo.contains("effects"), "echo must drop effects: {echo}");
    }

    #[test]
    fn client_pull_and_cursor_decode() {
        let pull: ClientFrame = serde_json::from_str(r#"{"type":"pull","version":42}"#).unwrap();
        match pull {
            ClientFrame::Pull { version, epoch } => {
                assert_eq!(version, 42);
                assert_eq!(epoch, None, "a pull that names no object decodes");
            }
            other => panic!("expected Pull, got {other:?}"),
        }
        let cursor: ClientFrame =
            serde_json::from_str(r#"{"type":"cursor","anchor":3,"head":9}"#).unwrap();
        match cursor {
            ClientFrame::Cursor { anchor, head } => {
                assert_eq!(anchor, 3);
                assert_eq!(head, 9);
            }
            other => panic!("expected Cursor, got {other:?}"),
        }
    }

    #[test]
    fn epoch_decodes_on_a_push_a_pull_and_a_resume() {
        let push: ClientFrame = serde_json::from_str(
            r#"{"type":"push","version":7,"epoch":"e","updates":[{"clientID":"a","changes":[[0,"x"]]}]}"#,
        )
        .unwrap();
        match push {
            ClientFrame::Push { version, epoch, .. } => {
                assert_eq!(version, 7);
                assert_eq!(epoch.as_deref(), Some("e"));
            }
            other => panic!("expected Push, got {other:?}"),
        }
        let pull: ClientFrame =
            serde_json::from_str(r#"{"type":"pull","version":42,"epoch":"e"}"#).unwrap();
        match pull {
            ClientFrame::Pull { version, epoch } => {
                assert_eq!(version, 42);
                assert_eq!(epoch.as_deref(), Some("e"));
            }
            other => panic!("expected Pull, got {other:?}"),
        }
        let q: DocQuery =
            serde_json::from_str(r#"{"path":"a","w":"win-1","version":12,"epoch":"e"}"#).unwrap();
        assert_eq!(q.version, Some(12));
        assert_eq!(q.epoch.as_deref(), Some("e"));
        let q: DocQuery = serde_json::from_str(r#"{"path":"a","w":"win-1","version":12}"#).unwrap();
        assert_eq!(q.epoch, None, "a resume that names no object decodes");
        // The reason a refused push names on the wire.
        assert_eq!(push_error_reason(&PushError::WrongEpoch), "wrong-epoch");
        assert_eq!(push_error_reason(&PushError::Resetting), "resetting");
        assert_eq!(push_error_reason(&PushError::Removed), "removed");
        assert_eq!(push_error_reason(&PushError::Moving), "moving");
        assert_eq!(push_error_reason(&PushError::NotRecorded), "not-recorded");
    }

    #[test]
    fn client_unknown_or_malformed_frames_reject() {
        // Unknown tags and missing fields are protocol errors (the route
        // answers `error` + close, never a silent drop), so the decode
        // itself must fail.
        for bad in [
            r#"{"type":"nope"}"#,
            r#"{"version":1}"#,
            r#"{"type":"push","updates":[]}"#,
            r#"{"type":"pull"}"#,
            r#"{"type":"cursor","anchor":1}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientFrame>(bad).is_err(),
                "must reject: {bad}"
            );
        }
    }

    // ---- server -> client ----------------------------------------------

    #[test]
    fn server_snapshot_pins_the_wire_shape() {
        let full = ServerFrame::Snapshot {
            path: "notes/a.md".into(),
            reset: None,
            landed: None,
            version: 3,
            epoch: "0123456789abcdef0123456789abcdef".into(),
            doc: "hi".into(),
            dirty: false,
            conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: Some("1751234567890123456".into()),
            size: None,
            cursors: vec![PeerCursor {
                id: 7,
                w: "win-1".into(),
                anchor: 2,
                head: 5,
                version: 3,
            }],
        };
        assert_eq!(
            enc(&full),
            r#"{"type":"snapshot","path":"notes/a.md","version":3,"epoch":"0123456789abcdef0123456789abcdef","doc":"hi","dirty":false,"conflicted":false,"mtime_ns":"1751234567890123456","cursors":[{"id":7,"w":"win-1","anchor":2,"head":5,"version":3}]}"#
        );
        // Disk state unknown (e.g. after `removed`): mtime_ns is null, not
        // omitted; the client stamps savedMtimeNs unconditionally.
        let unknown = ServerFrame::Snapshot {
            path: "a".into(),
            reset: None,
            landed: None,
            version: 0,
            epoch: "e".into(),
            doc: String::new(),
            dirty: true,
            conflicted: true,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: None,
            size: None,
            cursors: vec![],
        };
        assert_eq!(
            enc(&unknown),
            r#"{"type":"snapshot","path":"a","version":0,"epoch":"e","doc":"","dirty":true,"conflicted":true,"mtime_ns":null,"cursors":[]}"#
        );
        // A conflicted session names its conflict's disk side: a file time,
        // or null for a gone file, and the side's name.
        for (side, named) in [
            (
                Some("1751234567890123999".to_string()),
                r#""1751234567890123999""#,
            ),
            (None, "null"),
        ] {
            let conflicted = ServerFrame::Snapshot {
                path: "a".into(),
                reset: None,
                landed: None,
                version: 1,
                epoch: "e".into(),
                doc: "mine".into(),
                dirty: true,
                conflicted: true,
                conflict_disk_mtime_ns: Some(side),
                conflict_disk_side: Some("0123456789abcdef".into()),
                mtime_ns: Some("1751234567890123456".into()),
                size: Some(4),
                cursors: vec![],
            };
            assert_eq!(
                enc(&conflicted),
                format!(
                    r#"{{"type":"snapshot","path":"a","version":1,"epoch":"e","doc":"mine","dirty":true,"conflicted":true,"conflict_disk_mtime_ns":{named},"conflict_disk_side":"0123456789abcdef","mtime_ns":"1751234567890123456","size":4,"cursors":[]}}"#
                )
            );
        }
    }

    #[test]
    fn server_conflict_pins_the_wire_shape() {
        let active = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: Some("1751234567890123456".into()),
            disk_side: Some("0123456789abcdef".into()),
        };
        assert_eq!(
            enc(&active),
            r#"{"type":"conflict","active":true,"disk_mtime_ns":"1751234567890123456","disk_side":"0123456789abcdef"}"#
        );
        // A conflict over a gone file names the side's name and no time.
        let gone = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: None,
            disk_side: Some("0123456789abcdef".into()),
        };
        assert_eq!(
            enc(&gone),
            r#"{"type":"conflict","active":true,"disk_side":"0123456789abcdef"}"#
        );
        // A conflict's end names no side.
        let inactive = ServerFrame::Conflict {
            active: false,
            disk_mtime_ns: None,
            disk_side: None,
        };
        assert_eq!(enc(&inactive), r#"{"type":"conflict","active":false}"#);
    }

    #[test]
    fn server_updates_and_push_acks_pin_the_wire_shape() {
        // Round-trip through WireUpdate: the broadcast serialization must
        // stay byte-identical to the client's `ChangeSet.toJSON()` form.
        let entry: WireUpdate =
            serde_json::from_value(serde_json::json!({"clientID":"$disk","changes":[2,[1,"z"]]}))
                .unwrap();
        let updates = ServerFrame::Updates {
            version: 4,
            epoch: "e".into(),
            updates: vec![entry],
        };
        assert_eq!(
            enc(&updates),
            r#"{"type":"updates","version":4,"epoch":"e","updates":[{"clientID":"$disk","changes":[2,[1,"z"]]}]}"#
        );
        // The opening frame of a resume that named the object and is
        // current: the same frame with no update in it.
        assert_eq!(
            enc(&ServerFrame::Updates {
                version: 4,
                epoch: "e".into(),
                updates: vec![],
            }),
            r#"{"type":"updates","version":4,"epoch":"e","updates":[]}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushOk {
                version: 5,
                epoch: "e".into(),
            }),
            r#"{"type":"push-ok","version":5,"epoch":"e"}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushStale {
                version: 9,
                epoch: "e".into(),
            }),
            r#"{"type":"push-stale","version":9,"epoch":"e"}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushFailed {
                version: 9,
                epoch: "e".into(),
                message: "write failed".into(),
            }),
            r#"{"type":"push-failed","version":9,"epoch":"e","message":"write failed"}"#
        );
        let entry: WireUpdate = serde_json::from_str(
            r#"{"clientID":"c","seq":9007199254740991,"changes":[2],"effects":[true]}"#,
        )
        .unwrap();
        assert_eq!(
            enc(&ServerFrame::Updates {
                version: 9,
                epoch: "e".into(),
                updates: vec![entry],
            }),
            r#"{"type":"updates","version":9,"epoch":"e","updates":[{"clientID":"c","changes":[2],"seq":9007199254740991}]}"#
        );
    }

    #[test]
    fn server_cursor_frames_pin_the_wire_shape() {
        let moved = ServerFrame::Cursor {
            id: 7,
            w: "win-1".into(),
            anchor: 10,
            head: 10,
            version: 6,
        };
        assert_eq!(
            enc(&moved),
            r#"{"type":"cursor","id":7,"w":"win-1","anchor":10,"head":10,"version":6}"#
        );
        assert_eq!(
            enc(&ServerFrame::CursorGone { id: 7 }),
            r#"{"type":"cursor-gone","id":7}"#
        );
    }

    #[test]
    fn server_flush_pins_success_and_failure_shapes() {
        let clean = ServerFrame::Flush {
            dirty: false,
            mtime_ns: Some("1751234567890123456".into()),
            size: Some(3),
            error: None,
        };
        assert_eq!(
            enc(&clean),
            r#"{"type":"flush","dirty":false,"mtime_ns":"1751234567890123456","size":3}"#
        );
        let failed = ServerFrame::Flush {
            dirty: true,
            mtime_ns: None,
            size: None,
            error: Some("write failed".into()),
        };
        assert_eq!(
            enc(&failed),
            r#"{"type":"flush","dirty":true,"error":"write failed"}"#
        );
    }

    #[test]
    fn server_lifecycle_frames_pin_the_wire_shape() {
        assert_eq!(
            enc(&ServerFrame::Hello { caps: CAPS }),
            r#"{"type":"hello","caps":["durable-ack","lineage"]}"#
        );
        assert_eq!(hello_frame(), enc(&ServerFrame::Hello { caps: CAPS }));
        assert_eq!(enc(&ServerFrame::Removed), r#"{"type":"removed"}"#);
        assert_eq!(
            enc(&ServerFrame::Error {
                message: "bad changeset".into(),
                reason: "bad-changeset",
            }),
            r#"{"type":"error","message":"bad changeset","reason":"bad-changeset"}"#
        );
        assert_eq!(
            enc(&ServerFrame::Closed { reason: "reset" }),
            r#"{"type":"closed","reason":"reset"}"#
        );
    }

    #[test]
    fn doc_query_decodes_path_w_and_optional_version() {
        // Axum's Query extractor deserializes through serde exactly like
        // this; pin the parameter names the SPA puts in the URL.
        let q: DocQuery =
            serde_json::from_str(r#"{"path":"notes/a.md","w":"win-1","version":12}"#).unwrap();
        assert_eq!(q.path, "notes/a.md");
        assert_eq!(q.w, "win-1");
        assert_eq!(q.version, Some(12));
        let q: DocQuery = serde_json::from_str(r#"{"path":"a","w":"win-1"}"#).unwrap();
        assert_eq!(q.version, None);
        // Both path and w are required; a client that omits either never
        // gets a socket.
        assert!(serde_json::from_str::<DocQuery>(r#"{"path":"a"}"#).is_err());
        assert!(serde_json::from_str::<DocQuery>(r#"{"w":"win-1"}"#).is_err());
    }

    // ---- the opening frame, over a real route -----------------------------

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    const HELLO: &str = r#"{"type":"hello","caps":["durable-ack","lineage"]}"#;

    /// The page's attach window: how long it waits for a socket's first
    /// frame before it counts the dial as failed.
    const ATTACH_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

    /// A tenant's state over one workspace holding one note.
    pub(crate) fn note_state() -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.write_text("a.md", "one note\n").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    /// Serve the doc route over `state` on a loopback port.
    pub(in crate::path_gate) async fn serve(
        state: Arc<AppState>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .route("/api/doc/ws", axum::routing::get(api_doc_ws))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address, server)
    }

    async fn dial(address: std::net::SocketAddr, path: &str) -> Client {
        let (client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/doc/ws?path={path}&w=win-1"
        ))
        .await
        .expect("dial the doc route");
        client
    }

    /// The next text frame within `window`, or `None` when the socket stays
    /// silent for all of it.
    async fn text_within(client: &mut Client, window: std::time::Duration) -> Option<String> {
        use futures::StreamExt;
        let message = tokio::time::timeout(window, client.next()).await.ok()?;
        match message {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => Some(text.to_string()),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// One dial read to its close: the text frames in order, then the close
    /// frame's code and reason.
    async fn whole_exchange(
        address: std::net::SocketAddr,
        path: &str,
    ) -> (Vec<String>, Option<(u16, String)>) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut client = dial(address, path).await;
        let mut texts = Vec::new();
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
                .await
                .expect("the socket ends within the deadline");
            match message {
                Some(Ok(Sent::Text(text))) => texts.push(text.to_string()),
                Some(Ok(Sent::Close(frame))) => {
                    let close = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                    return (texts, close);
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return (texts, None),
            }
        }
    }

    /// The exchange of a dial the route refuses: its error frame last, then
    /// the policy close, both naming `reason`, and before them the hello.
    fn assert_hello_then_refusal(
        texts: &[String],
        close: Option<(u16, String)>,
        reason: &'static str,
    ) {
        let last: Value =
            serde_json::from_str(texts.last().expect("an error frame before the close"))
                .expect("server frames are JSON");
        assert_eq!(last["type"], "error", "{texts:?}");
        assert_eq!(last["reason"], reason, "{texts:?}");
        assert_eq!(close, Some((1008, reason.to_string())), "{texts:?}");
        assert_eq!(
            texts.first().map(String::as_str),
            Some(HELLO),
            "the hello precedes the error frame: {texts:?}"
        );
        assert_eq!(texts.len(), 2, "the hello and the error frame alone");
    }

    #[test]
    fn hello_is_the_first_message_while_the_snapshot_is_not_built_yet() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                use futures::StreamExt;
                let (_cfg, _root, state) = note_state();
                let (address, server) = serve(state).await;
                // A first attach reads the note on the blocking pool. Hold
                // the pool's one thread, so the snapshot cannot be built
                // until the test lets go.
                let (started_tx, started_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                let blocker = tokio::task::spawn_blocking(move || {
                    started_tx.send(()).unwrap();
                    // Ends too when a failed assertion drops the sender.
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(60));
                });
                started_rx.await.unwrap();

                let mut client = dial(address, "a.md").await;
                assert_eq!(
                    text_within(&mut client, ATTACH_WINDOW).await.as_deref(),
                    Some(HELLO),
                    "the first message arrives inside the page's attach window \
                     while the attach still waits"
                );
                let early =
                    tokio::time::timeout(std::time::Duration::from_millis(200), client.next())
                        .await;
                assert!(
                    early.is_err(),
                    "a second message arrived with the blocking pool held, so this \
                     test does not hold the attach: {early:?}"
                );

                release_tx.send(()).unwrap();
                blocker.await.unwrap();
                let second: Value = serde_json::from_str(
                    &text_within(&mut client, std::time::Duration::from_secs(30))
                        .await
                        .expect("the snapshot once the pool is free"),
                )
                .expect("server frames are JSON");
                assert_eq!(second["type"], "snapshot", "{second}");
                assert_eq!(second["doc"], "one note\n", "{second}");
                server.abort();
            });
    }

    /// A document socket's first frame is its `hello`, whose `caps` name
    /// `durable-ack` then `lineage` and nothing else, and the frame carries
    /// no other field.
    #[tokio::test]
    async fn a_document_socket_opens_with_a_hello_whose_caps_are_durable_ack_and_lineage() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let mut page = dial(address, "a.md").await;
        let first: Value = serde_json::from_str(
            &text_within(&mut page, ATTACH_WINDOW)
                .await
                .expect("a first frame inside the page's attach window"),
        )
        .expect("server frames are JSON");
        assert_eq!(
            first,
            serde_json::json!({"type": "hello", "caps": ["durable-ack", "lineage"]}),
            "the first frame of a document socket, whole"
        );
        server.abort();
    }

    #[tokio::test]
    async fn malformed_named_attaches_precede_workspace_errors() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        for query in [
            "client=",
            "client=ok&epoch=old&version=1",
            "client=ok&epoch=old&version=1&base_sha256=xyz",
        ] {
            let (mut client, error) = open_note_with(address, query).await;
            assert_eq!(error["reason"], "attach-failed", "{error}");
            assert_policy_close(&mut client, "attach-failed").await;
        }
        server.abort();
    }

    #[tokio::test]
    async fn a_missing_workspace_hears_hello_then_its_error_frame_and_the_close() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        let (texts, close) = whole_exchange(address, "a.md").await;
        assert_hello_then_refusal(&texts, close, "no-workspace");
        server.abort();
    }

    /// A document whose recovery record could not be written is refused
    /// live editing with the reason a page stops for good on.
    #[tokio::test]
    async fn a_document_whose_record_cannot_fit_hears_doc_too_large() {
        let (_cfg, root, state) = note_state();
        std::fs::write(root.path().join("big.md"), "\u{1}".repeat(5 * 1024 * 1024)).unwrap();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "big.md").await;
        assert_hello_then_refusal(&texts, close, "doc-too-large");
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_attach_hears_hello_then_its_error_frame_and_the_close() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "missing.md").await;
        assert_hello_then_refusal(&texts, close, "attach-failed");
        server.abort();
    }

    // ---- a dial that names a file root ------------------------------------

    /// The path a draft's primary file has in its own root. A user file can
    /// have the same spelling in the workspace root.
    const DRAFT_SPELLING: &str = "untitled/draft.md";

    /// What the error frame says to a dial that names another root.
    const WORKSPACE_FILES_ONLY: &str = "document sessions serve workspace files only: \
         a draft is read and written through /api/fs with root=draft";

    /// A tenant's state over one workspace that holds, when `user_text` is
    /// given, a user file at [`DRAFT_SPELLING`].
    fn draft_spelling_state(user_text: Option<&str>) -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        if let Some(text) = user_text {
            std::fs::create_dir_all(root.path().join("untitled")).unwrap();
            workspace.write_text(DRAFT_SPELLING, text).unwrap();
        }
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    pub(in crate::path_gate) async fn dial_query(
        address: std::net::SocketAddr,
        query: &str,
    ) -> Client {
        let (client, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/api/doc/ws?{query}"))
                .await
                .expect("dial the doc route");
        client
    }

    /// One dial the route refuses for the root it names: the hello, the
    /// error frame with the permanent reason and [`WORKSPACE_FILES_ONLY`],
    /// then the policy close. The frame after the hello is read before any
    /// close is waited for, so a dial the route attached fails here on the
    /// snapshot it was sent.
    async fn assert_root_refusal(address: std::net::SocketAddr, query: &str) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut client = dial_query(address, query).await;
        assert_eq!(
            text_within(&mut client, ATTACH_WINDOW).await.as_deref(),
            Some(HELLO),
            "`{query}`: the hello comes first"
        );
        let second: Value = serde_json::from_str(
            &text_within(&mut client, std::time::Duration::from_secs(30))
                .await
                .expect("a frame after the hello"),
        )
        .expect("server frames are JSON");
        assert_eq!(
            second["type"], "error",
            "a dial with `{query}` was not refused: {second}"
        );
        assert_eq!(second["reason"], "attach-failed", "`{query}`: {second}");
        assert_eq!(
            second["message"], WORKSPACE_FILES_ONLY,
            "`{query}`: {second}"
        );
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 1008, "`{query}`");
                assert_eq!(frame.reason.to_string(), "attach-failed", "`{query}`");
            }
            other => panic!("`{query}`: expected the policy close, got {other:?}"),
        }
    }

    /// A draft's path can spell a user file's. A dial that names the draft
    /// root is not attached to that user file: it is refused, no session is
    /// made for the path, and the file is as it was.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_beside_a_user_file_of_its_spelling() {
        let (_cfg, root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state.clone()).await;
        assert_root_refusal(
            address,
            "path=untitled/draft.md&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        assert!(
            state.workspace.docs.get(DRAFT_SPELLING).is_none(),
            "the refused dial left a session on the user file"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join(DRAFT_SPELLING)).unwrap(),
            "user text\n"
        );
        server.abort();
    }

    /// Every shape that names another root is refused alike: the draft root
    /// with no id, an id with no root, and the transfer-only root.
    #[tokio::test]
    async fn a_draft_id_alone_and_the_filesystem_root_are_refused_as_the_draft_root_is() {
        let (_cfg, _root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state.clone()).await;
        for tag in [
            "root=draft",
            "draft_id=d1",
            "root=filesystem",
            "root=elsewhere",
        ] {
            assert_root_refusal(address, &format!("path=untitled/draft.md&w=win-1&{tag}")).await;
            assert!(
                state.workspace.docs.get(DRAFT_SPELLING).is_none(),
                "`{tag}`: the refused dial left a session on the user file"
            );
        }
        server.abort();
    }

    /// The refusal is of the root, not of a missing file: where no user file
    /// has the draft's spelling the dial hears the same sentence.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_where_no_user_file_has_its_spelling() {
        let (_cfg, _root, state) = draft_spelling_state(None);
        let (address, server) = serve(state).await;
        assert_root_refusal(
            address,
            "path=untitled/draft.md&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        server.abort();
    }

    /// A tenant with no workspace tells a dial to come back. A dial that
    /// names the draft root is told the permanent reason there too: no
    /// redial of it can attach.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_hears_the_permanent_reason_with_no_workspace() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        assert_root_refusal(
            address,
            "path=untitled/draft.md&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        server.abort();
    }

    /// Structural query errors fail before the upgrade.
    #[tokio::test]
    async fn a_dial_naming_a_non_numeric_version_fails_the_handshake() {
        let (_cfg, _root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state).await;
        let dial = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/doc/ws?path=untitled/draft.md&w=win-1&version=invalid"
        ))
        .await;
        match dial {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status().as_u16(), 400);
            }
            Ok(_) => panic!("a dial naming an invalid version upgraded"),
            Err(other) => panic!("expected the handshake refused with a status, got {other:?}"),
        }
        server.abort();
    }

    /// Naming the workspace root is the untagged dial said aloud.
    #[tokio::test]
    async fn a_dial_naming_the_workspace_root_attaches_as_an_untagged_one() {
        let (_cfg, _root, state) = draft_spelling_state(Some("user text\n"));
        let (address, server) = serve(state).await;
        let mut client = dial_query(address, "path=untitled/draft.md&w=win-1&root=workspace").await;
        assert_eq!(
            text_within(&mut client, ATTACH_WINDOW).await.as_deref(),
            Some(HELLO)
        );
        let second: Value = serde_json::from_str(
            &text_within(&mut client, std::time::Duration::from_secs(30))
                .await
                .expect("the snapshot after the hello"),
        )
        .expect("server frames are JSON");
        assert_eq!(second["type"], "snapshot", "{second}");
        assert_eq!(second["doc"], "user text\n", "{second}");
        server.abort();
    }

    // ---- the session object's id, over a real route -----------------------

    /// An id no session object has: the form is right, the bits are not.
    const ANOTHER_EPOCH: &str = "00000000000000000000000000000000";

    /// The edit that appends `x` to the note of [`note_state`].
    const APPEND_X: &str = r#"[{"clientID":"c1","changes":[9,[0,"x"]]}]"#;

    pub(in crate::path_gate) async fn next_frame(client: &mut Client) -> Value {
        let text = text_within(client, std::time::Duration::from_secs(30))
            .await
            .expect("a server frame within the deadline");
        serde_json::from_str(&text).expect("server frames are JSON")
    }

    /// The next `count` frames as their wire text.
    async fn next_texts(client: &mut Client, count: usize) -> Vec<String> {
        let mut texts = Vec::with_capacity(count);
        for _ in 0..count {
            texts.push(
                text_within(client, std::time::Duration::from_secs(30))
                    .await
                    .expect("a server frame within the deadline"),
            );
        }
        texts
    }

    async fn assert_silent(client: &mut Client, what: &str) {
        let extra = text_within(client, std::time::Duration::from_millis(200)).await;
        assert_eq!(extra, None, "{what}");
    }

    pub(in crate::path_gate) async fn send_text(client: &mut Client, frame: String) {
        use futures::SinkExt;
        client
            .send(tokio_tungstenite::tungstenite::Message::text(frame))
            .await
            .expect("send a client frame");
    }

    async fn assert_policy_close(client: &mut Client, reason: &str) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;

        let close = tokio::time::timeout(ATTACH_WINDOW, client.next())
            .await
            .expect("a policy close after the error");
        let Some(Ok(Sent::Close(Some(frame)))) = close else {
            panic!("expected a policy close, got {close:?}");
        };
        assert_eq!(u16::from(frame.code), 1008);
        assert_eq!(frame.reason.as_str(), reason);
    }

    /// A first attach of the note: the socket after its hello and snapshot,
    /// and the snapshot.
    async fn attach_note(address: std::net::SocketAddr) -> (Client, Value) {
        let mut client = dial_query(address, "path=a.md&w=win-1").await;
        assert_eq!(next_texts(&mut client, 1).await, [HELLO]);
        let snapshot = next_frame(&mut client).await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        (client, snapshot)
    }

    async fn open_note_with(address: std::net::SocketAddr, extra: &str) -> (Client, Value) {
        let mut client = dial_query(address, &format!("path=a.md&w=win-1&{extra}")).await;
        assert_eq!(next_texts(&mut client, 1).await, [HELLO]);
        let opening = next_frame(&mut client).await;
        (client, opening)
    }

    /// A socket's dial of a lost base on the note refused by the server
    /// with words holding `detail`, then closed: its error's whole message.
    #[cfg(unix)]
    pub(crate) async fn refused_rotation(
        state: Arc<AppState>,
        epoch: &str,
        reason: &str,
        detail: &str,
    ) -> String {
        let (address, server) = serve(state).await;
        let query = format!(
            "client=c1&epoch={epoch}&version=1&snapshot=1&base_sha256={}",
            "0".repeat(64)
        );
        let (mut client, error) = open_note_with(address, &query).await;
        assert_eq!(error["type"], "error", "{error}");
        assert_eq!(error["reason"], reason, "{error}");
        let message = error["message"].as_str().unwrap_or_default().to_string();
        assert!(message.contains(detail), "{error}");
        assert_policy_close(&mut client, reason).await;
        server.abort();
        message
    }

    /// Post `body` as JSON to `/api/doc/sync` through the tenant's whole
    /// router: the status and the answer's body.
    pub(crate) async fn post_sync(
        state: &Arc<AppState>,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        post_sync_raw(state, Some("application/json"), body.to_string()).await
    }

    /// Post `body` to `/api/doc/sync` with `content_type`, or with no content
    /// type: the status and the answer's body.
    async fn post_sync_raw(
        state: &Arc<AppState>,
        content_type: Option<&str>,
        body: String,
    ) -> (axum::http::StatusCode, Value) {
        let response = post_sync_response(state, content_type, body).await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let answer = serde_json::from_slice(&bytes).expect("the sync route answers JSON");
        (status, answer)
    }

    async fn post_sync_response(
        state: &Arc<AppState>,
        content_type: Option<&str>,
        body: String,
    ) -> Response {
        use tower::ServiceExt;
        let mut request = axum::http::Request::post("/api/doc/sync");
        if let Some(content_type) = content_type {
            request = request.header(axum::http::header::CONTENT_TYPE, content_type);
        }
        crate::router(Arc::clone(state))
            .oneshot(request.body(axum::body::Body::from(body)).unwrap())
            .await
            .unwrap()
    }

    async fn assert_push_refused(client: &mut Client, push: &Value, reason: &str) {
        send_text(client, push.to_string()).await;
        let error = next_frame(client).await;
        assert_eq!(error["type"], "error", "{push}: {error}");
        assert_eq!(error["reason"], reason, "{push}: {error}");
        assert_policy_close(client, reason).await;
    }

    #[tokio::test]
    async fn named_attach_validates_client_snapshot_and_complete_base_after_hello() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        for extra in [
            "client=",
            "client=a.b",
            "client=%C3%A9",
            &format!("client={}", "a".repeat(65)),
            "snapshot=0",
            "snapshot=true",
            "client=c&epoch=e&version=0",
            "client=c&epoch=e&version=0&base_sha256=",
            "client=c&epoch=e&version=0&base_sha256=1234",
            &format!("client=c&epoch=e&version=0&base_sha256={}", "z".repeat(64)),
        ] {
            let (mut client, error) = open_note_with(address, extra).await;
            assert_eq!(error["type"], "error", "{extra}: {error}");
            assert_eq!(error["reason"], "attach-failed", "{extra}: {error}");
            assert_policy_close(&mut client, "attach-failed").await;
            assert!(state.workspace.docs.get("a.md").is_none(), "{extra}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn named_snapshots_classify_partial_forced_and_mismatched_bases() {
        use sha2::Digest;

        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let name = format!("A_0-{}", "a".repeat(60));
        let (_, first) = open_note_with(
            address,
            &format!("client={name}&version=0&base_sha256=bad&mtime_ns=bad"),
        )
        .await;
        let epoch = epoch_of(&first);
        assert_eq!(
            first,
            serde_json::json!({
                "type":"snapshot", "path":"a.md", "version":0, "epoch":epoch,
                "doc":"one note\n", "dirty":false, "conflicted":false,
                "mtime_ns":first["mtime_ns"], "size":9, "cursors":[],
                "reset":"first", "landed":0,
            }),
        );
        let base = format!("client={name}&epoch={epoch}&version=0");
        let hash = format!("{:X}", sha2::Sha256::digest(b"one note\n"));
        let (_, answer) = open_note_with(address, &format!("{base}&base_sha256={hash}")).await;
        assert_eq!(
            answer,
            serde_json::json!({"type":"updates","version":0,"epoch":epoch,"updates":[]}),
        );
        let (_, gap) =
            open_note_with(address, &format!("{base}&base_sha256={hash}&snapshot=1")).await;
        let mut expected = first;
        expected["reset"] = "gap".into();
        assert_eq!(gap, expected);

        let (_, lost) = open_note_with(
            address,
            &format!("{base}&base_sha256={}&snapshot=1", "0".repeat(64)),
        )
        .await;
        assert_ne!(epoch_of(&lost), epoch);
        expected["epoch"] = lost["epoch"].clone();
        expected["reset"] = "lost".into();
        expected["landed"] = "unknown".into();
        assert_eq!(lost, expected);
        server.abort();
    }

    #[tokio::test]
    async fn a_bad_seq_is_fatal_only_for_named_pushes_and_unnamed_echoes_omit_it() {
        use serde_json::json;

        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut legacy, opening) = attach_note(address).await;
        let epoch = epoch_of(&opening);
        assert!(opening.get("landed").is_none() && opening.get("reset").is_none());
        for (version, seq) in [
            None,
            Some(Value::Null),
            Some(json!("1")),
            Some(json!({"n":1})),
            Some(json!([1])),
            Some(json!(true)),
            Some(json!(-1)),
            Some(json!(0)),
            Some(json!(1.5)),
            Some(json!(9007199254740992_u64)),
        ]
        .into_iter()
        .enumerate()
        {
            let (mut named, snapshot) = open_note_with(address, "client=c").await;
            assert_eq!(snapshot["version"], version, "{snapshot}");
            assert_eq!(snapshot["landed"], 0, "{snapshot}");
            let mut update = json!({"clientID":"c","changes":[9]});
            if let Some(seq) = &seq {
                update["seq"] = seq.clone();
            }
            let mut push =
                json!({"type":"push","version":version,"epoch":epoch,"updates":[update]});
            assert_push_refused(&mut named, &push, "bad-seq").await;

            push["updates"][0]["clientID"] = "legacy".into();
            send_text(&mut legacy, push.to_string()).await;
            assert_eq!(
                next_frame(&mut legacy).await,
                json!({"type":"updates","version":version,"epoch":epoch,
                    "updates":[{"clientID":"legacy","changes":[9]}]}),
                "{seq:?}",
            );
            assert_eq!(
                next_frame(&mut legacy).await,
                json!({"type":"push-ok","version":version + 1,"epoch":epoch}),
                "{seq:?}",
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn named_push_checks_reserved_author_then_epoch_then_the_whole_batch_before_version() {
        use serde_json::json;

        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut legacy, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        let (mut named, _) = open_note_with(address, "client=c").await;
        let mut push =
            json!({"type":"push","version":0,"updates":[{"clientID":"c","changes":[9]}]});
        assert_push_refused(&mut legacy, &push, "reserved-client-id").await;
        assert_push_refused(&mut named, &push, "wrong-epoch").await;
        let (mut named, _) = open_note_with(address, "client=c").await;
        push["updates"][0]["clientID"] = "$disk".into();
        assert_push_refused(&mut named, &push, "reserved-client-id").await;

        let first = json!({"clientID":"c","seq":2,"changes":[9,[0,"x"]]});
        for (author, seq) in [("other", 3), ("c", 1), ("c", 2), ("c", 4)] {
            for version in [0, 1] {
                let (mut named, opening) = open_note_with(address, "client=c").await;
                assert_eq!(opening["version"], 0);
                assert_eq!(opening["doc"], "one note\n");
                assert_eq!(opening["landed"], 0);
                let push = json!({
                    "type":"push","version":version,"epoch":epoch,
                    "updates":[first,{"clientID":author,"seq":seq,"changes":[10]}],
                });
                assert_push_refused(&mut named, &push, "bad-seq").await;
            }
        }
        let (_, opening) = open_note_with(address, "client=c").await;
        assert_eq!(opening["version"], 0);
        assert_eq!(opening["doc"], "one note\n");
        assert_eq!(opening["landed"], 0);
        server.abort();
    }

    #[tokio::test]
    async fn stale_pushes_keep_their_numbers_and_at_head_the_receipt_precedes_apply() {
        use serde_json::json;

        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut legacy, opening) = attach_note(address).await;
        let epoch = epoch_of(&opening);
        let (mut named, _) = open_note_with(address, "client=c").await;
        // The first entry maps to no change but still consumes one number
        // and one version. Numbers between batches may have been retired.
        for (base, updates, head) in [
            (
                0,
                json!([
                    {"clientID":"c","seq":1,"changes":[9]},
                    {"clientID":"c","seq":2,"changes":[9,[0,"x"]]},
                ]),
                2,
            ),
            (
                2,
                json!([{"clientID":"c","seq":7,"changes":[10,[0,"y"]]}]),
                3,
            ),
        ] {
            let mut push = json!({"type":"push","version":0,"epoch":epoch,"updates":updates});
            if base != 0 {
                send_text(&mut named, push.to_string()).await;
                assert_eq!(
                    next_frame(&mut named).await,
                    json!({"type":"push-stale","version":base,"epoch":epoch}),
                );
                push["version"] = base.into();
            }
            send_text(&mut named, push.to_string()).await;
            let echo = json!({"type":"updates","version":base,"epoch":epoch,"updates":updates});
            assert_eq!(next_frame(&mut named).await, echo);
            assert_eq!(next_frame(&mut legacy).await, echo);
            assert_eq!(
                next_frame(&mut named).await,
                json!({"type":"push-ok","version":head,"epoch":epoch}),
            );
        }
        let (_, resumed) = open_note_with(
            address,
            &format!("epoch={epoch}&version=2&base_sha256=ignored"),
        )
        .await;
        assert_eq!(
            resumed,
            json!({"type":"updates","version":2,"epoch":epoch,
            "updates":[{"clientID":"c","seq":7,"changes":[10,[0,"y"]]}]})
        );
        let mut duplicate = json!({"type":"push","version":2,"epoch":epoch,
            "updates":[{"clientID":"c","seq":7,"changes":[10,[0,"y"]]}]});
        send_text(&mut named, duplicate.to_string()).await;
        assert_eq!(
            next_frame(&mut named).await,
            json!({"type":"push-stale","version":3,"epoch":epoch}),
        );
        duplicate["version"] = 3.into();
        assert_push_refused(&mut named, &duplicate, "behind-receipt").await;
        assert_push_refused(&mut legacy, &duplicate, "reserved-client-id").await;
        let (_, snapshot) = open_note_with(address, "client=c").await;
        assert_eq!(snapshot["doc"], "one note\nxy");
        assert_eq!(snapshot["version"], 3);
        assert_eq!(snapshot["landed"], 7);
        server.abort();
    }

    #[tokio::test]
    async fn a_named_failed_push_retries_on_the_same_socket_with_its_number() {
        use serde_json::json;

        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (mut named, opening) = open_note_with(address, "client=c").await;
        let epoch = epoch_of(&opening);
        let updates = json!([{"clientID":"c","seq":7,"changes":[9,[0,"x"]]}]);
        let push = json!({"type":"push","version":0,"epoch":epoch,"updates":updates});
        state.workspace.docs.test_set_push_deadline(Duration::ZERO);
        send_text(&mut named, push.to_string()).await;
        let failed = next_frame(&mut named).await;
        let message = failed["message"].as_str().unwrap();
        assert!(!message.is_empty());
        assert_eq!(
            failed,
            json!({"type":"push-failed","version":0,"epoch":epoch,"message":message}),
        );
        state
            .workspace
            .docs
            .test_set_push_deadline(Duration::from_millis(1500));
        send_text(&mut named, push.to_string()).await;
        assert_eq!(
            next_frame(&mut named).await,
            json!({"type":"updates","version":0,"epoch":epoch,"updates":updates}),
        );
        assert_eq!(
            next_frame(&mut named).await,
            json!({"type":"push-ok","version":1,"epoch":epoch}),
        );
        let (_, snapshot) = open_note_with(address, "client=c").await;
        assert_eq!(snapshot["doc"], "one note\nx");
        assert_eq!(snapshot["landed"], 7);
        server.abort();
    }

    #[tokio::test]
    async fn malformed_changes_precede_the_named_seq_check() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        for line in ["x\ny", "x\ry"] {
            let (mut named, snapshot) = open_note_with(address, "client=c").await;
            let push = serde_json::json!({
                "type":"push", "version":0, "epoch":snapshot["epoch"],
                "updates":[{"clientID":"c","seq":"bad","changes":[9,[0,line]]}],
            });
            assert_push_refused(&mut named, &push, "malformed-frame").await;
        }
        server.abort();
    }

    /// Hold the old socket after it read a push. Queue a peer frame, then
    /// end the attachment via a real second dial before that push runs.
    #[tokio::test]
    async fn a_replaced_socket_drains_its_fifo_then_errors_and_closes_despite_a_raced_push() {
        for reason in ["superseded", "wrong-epoch"] {
            let (_cfg, root, state) = note_state();
            let (address, server) = serve(state.clone()).await;
            let (mut old, first) = open_note_with(address, "client=c").await;
            let epoch = epoch_of(&first);
            let workspace = state.workspace.test_workspace().unwrap();
            let peer = state
                .workspace
                .docs
                .attach(&workspace, "a.md", "peer", None)
                .await
                .unwrap();
            let (read, release) = test_wait_before_next_push_task(root.path());
            let push = serde_json::json!({
                "type":"push", "version":0, "epoch":epoch,
                "updates":[{"clientID":"c","seq":1,"changes":[9,[0,"x"]]}],
            });
            send_text(&mut old, push.to_string()).await;
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .unwrap()
                .unwrap();
            peer.cursor(1, 2);
            let replacement = if reason == "superseded" {
                "client=c".to_string()
            } else {
                format!(
                    "client=other&epoch={epoch}&version=1&base_sha256={}",
                    "0".repeat(64)
                )
            };
            let (_new, snapshot) = open_note_with(address, &replacement).await;
            release.send(()).unwrap();
            assert_eq!(snapshot["doc"], "one note\n", "{reason}: {snapshot}");
            assert_eq!(snapshot["version"], 0, "{reason}: {snapshot}");
            assert_eq!(epoch_of(&snapshot) == epoch, reason == "superseded");
            let cursor = next_frame(&mut old).await;
            assert_eq!(cursor["type"], "cursor", "{reason}: {cursor}");
            let error = next_frame(&mut old).await;
            assert_eq!(error["type"], "error", "{reason}: {error}");
            assert_eq!(error["reason"], reason, "{error}");
            assert_policy_close(&mut old, reason).await;
            server.abort();
        }
    }

    /// The id a frame names its session object by.
    fn epoch_of(frame: &Value) -> String {
        frame["epoch"]
            .as_str()
            .unwrap_or_else(|| panic!("the frame names no session object: {frame}"))
            .to_string()
    }

    /// The tail of a resume's incremental answer for a session that holds
    /// one unflushed update and no conflict.
    fn resumed_tail(token: &Value, size: &Value) -> [String; 2] {
        [
            r#"{"type":"conflict","active":false}"#.to_string(),
            format!(r#"{{"type":"flush","dirty":true,"mtime_ns":{token},"size":{size}}}"#),
        ]
    }

    #[tokio::test]
    async fn epoch_names_the_session_object_on_every_versioned_frame() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut client, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        assert_eq!(epoch.len(), 32, "128 bits as hex: {epoch}");
        assert!(
            epoch
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "lowercase hex: {epoch}"
        );

        send_text(
            &mut client,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        assert_eq!(
            next_texts(&mut client, 2).await,
            [
                format!(
                    r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#
                ),
                format!(r#"{{"type":"push-ok","version":1,"epoch":"{epoch}"}}"#),
            ]
        );

        // The same base again is stale now.
        send_text(
            &mut client,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        assert_eq!(
            next_texts(&mut client, 1).await,
            [format!(
                r#"{{"type":"push-stale","version":1,"epoch":"{epoch}"}}"#
            )]
        );
        server.abort();
    }

    #[tokio::test]
    async fn epoch_resume_naming_the_object_opens_with_an_updates_frame() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut first, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut first,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let echo = next_texts(&mut first, 2).await;
        assert!(
            echo[1].starts_with(r#"{"type":"push-ok","version":1"#),
            "{echo:?}"
        );
        let token = Value::from(state_token(address).await);
        let size = Value::from(9);

        // Current: the opening frame is empty and still says which object
        // answers.
        let mut current = dial_query(
            address,
            &format!("path=a.md&w=win-2&version=1&epoch={epoch}"),
        )
        .await;
        let mut expected = vec![
            HELLO.to_string(),
            format!(r#"{{"type":"updates","version":1,"epoch":"{epoch}","updates":[]}}"#),
        ];
        expected.extend(resumed_tail(&token, &size));
        assert_eq!(next_texts(&mut current, 4).await, expected);
        assert_silent(&mut current, "a resume's answer ends with the flush frame").await;

        // Behind by one: the opening frame carries what was missed.
        let mut behind = dial_query(
            address,
            &format!("path=a.md&w=win-3&version=0&epoch={epoch}"),
        )
        .await;
        let mut expected = vec![
            HELLO.to_string(),
            format!(r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        ];
        expected.extend(resumed_tail(&token, &size));
        assert_eq!(next_texts(&mut behind, 4).await, expected);
        server.abort();
    }

    /// The session's disk token as its snapshot spells it: a decimal string.
    /// Read from a fresh attach, which leaves every other socket's stream
    /// untouched.
    async fn state_token(address: std::net::SocketAddr) -> String {
        let mut probe = dial_query(address, "path=a.md&w=win-probe").await;
        assert_eq!(next_texts(&mut probe, 1).await, [HELLO]);
        let snapshot = next_frame(&mut probe).await;
        snapshot["mtime_ns"]
            .as_str()
            .expect("a seeded session has a disk token")
            .to_string()
    }

    #[tokio::test]
    async fn epoch_resume_naming_another_object_gets_a_snapshot() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut first, _) = attach_note(address).await;
        send_text(
            &mut first,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        next_texts(&mut first, 2).await;

        // The version is inside the log, where a resume that names no object
        // is answered incrementally.
        let mut other = dial_query(
            address,
            &format!("path=a.md&w=win-2&version=1&epoch={ANOTHER_EPOCH}"),
        )
        .await;
        assert_eq!(next_texts(&mut other, 1).await, [HELLO]);
        let answer = next_frame(&mut other).await;
        assert_eq!(answer["type"], "snapshot", "{answer}");
        assert_eq!(answer["version"], 1, "{answer}");
        assert_eq!(answer["doc"], "one note\nx", "{answer}");
        assert_ne!(epoch_of(&answer), ANOTHER_EPOCH, "{answer}");
        assert_silent(&mut other, "a snapshot answer is the snapshot alone").await;
        server.abort();
    }

    /// A resume that names a version and no object gets a snapshot wherever
    /// its version is: a version read from another object, as one from
    /// before a restart is, can sit inside this object's log and name text
    /// this object never held.
    #[tokio::test]
    async fn epoch_resume_naming_no_object_gets_a_snapshot() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut first, snapshot) = attach_note(address).await;
        send_text(
            &mut first,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        next_texts(&mut first, 2).await;
        let epoch = epoch_of(&snapshot);

        for (w, version) in [("win-2", 1), ("win-3", 0), ("win-4", 7)] {
            let mut resumed =
                dial_query(address, &format!("path=a.md&w={w}&version={version}")).await;
            assert_eq!(next_texts(&mut resumed, 1).await, [HELLO]);
            let answer = next_frame(&mut resumed).await;
            assert_eq!(
                (
                    answer["type"].as_str(),
                    answer["version"].as_u64(),
                    answer["doc"].as_str()
                ),
                (Some("snapshot"), Some(1), Some("one note\nx")),
                "a resume at version {version} that names no object: {answer}"
            );
            assert_eq!(epoch_of(&answer), epoch, "{answer}");
            assert_silent(&mut resumed, "a snapshot answer is the snapshot alone").await;
        }
        server.abort();
    }

    /// A page of the previous release, open across a restart, resumes at the
    /// version it confirmed with the old object, naming no object, while the
    /// file changed under the restart: the new object, at version 0 too,
    /// answers with a snapshot of the file's text, never with an empty
    /// catch-up that leaves the page on text the file no longer holds.
    #[tokio::test]
    async fn a_resume_naming_no_object_after_a_restart_gets_the_files_text() {
        let (_cfg, _root, state) = note_state();
        state
            .workspace
            .test_workspace()
            .unwrap()
            .write_text("a.md", "two note\n")
            .unwrap();
        let (address, server) = serve(state).await;
        let mut resumed = dial_query(address, "path=a.md&w=win-1&version=0").await;
        assert_eq!(next_texts(&mut resumed, 1).await, [HELLO]);
        let answer = next_frame(&mut resumed).await;
        assert_eq!(
            (answer["type"].as_str(), answer["doc"].as_str()),
            (Some("snapshot"), Some("two note\n")),
            "the answer to a resume that names no object after a restart: {answer}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn epoch_push_naming_another_object_is_refused_and_applies_nothing() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (mut writer, _) = attach_note(address).await;
        let (mut peer, _) = attach_note(address).await;

        send_text(
            &mut writer,
            format!(
                r#"{{"type":"push","version":0,"epoch":"{ANOTHER_EPOCH}","updates":{APPEND_X}}}"#
            ),
        )
        .await;
        let refusal = next_frame(&mut writer).await;
        assert_eq!(refusal["type"], "error", "{refusal}");
        assert_eq!(refusal["reason"], "wrong-epoch", "{refusal}");
        assert_policy_close(&mut writer, "wrong-epoch").await;

        let session = state.workspace.docs.get("a.md").expect("the session lives");
        assert_eq!(session.authority_view().0, "one note\n");
        assert_eq!(session.http_read_view().authority_version, 0);
        // The other attachment hears of the writer leaving and of no update.
        let heard = text_within(&mut peer, std::time::Duration::from_millis(300)).await;
        assert!(
            heard
                .as_deref()
                .is_none_or(|text| !text.contains("\"updates\"")),
            "a refused push was fanned: {heard:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn epoch_push_naming_the_object_is_applied() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (mut writer, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut writer,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let answer = next_texts(&mut writer, 2).await;
        assert_eq!(
            answer[1],
            format!(r#"{{"type":"push-ok","version":1,"epoch":"{epoch}"}}"#)
        );
        let session = state.workspace.docs.get("a.md").expect("the session lives");
        assert_eq!(session.authority_view().0, "one note\nx");
        server.abort();
    }

    /// A push whose one update inserts `line` at the note's end, a change set
    /// that spans the note, over a real socket: the writer hears
    /// `malformed-frame` and the policy close, and nothing of the push is
    /// applied, logged or fanned.
    async fn assert_a_push_inserting_is_malformed(line: &str) {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (mut writer, _) = attach_note(address).await;
        let (mut peer, _) = attach_note(address).await;

        let updates = serde_json::json!([{ "clientID": "c1", "changes": [9, [0, line]] }]);
        send_text(
            &mut writer,
            format!(r#"{{"type":"push","version":0,"updates":{updates}}}"#),
        )
        .await;
        let (before, answer, close) = answer_to_push(&mut writer).await;
        assert!(before.is_empty(), "frames before the answer: {before:?}");
        assert_eq!(answer["type"], "error", "{answer}");
        assert_eq!(answer["reason"], "malformed-frame", "{answer}");
        assert_eq!(close, Some((1008, "malformed-frame".to_string())));

        let session = state.workspace.docs.get("a.md").expect("the session lives");
        assert_eq!(session.authority_view().0, "one note\n");
        assert_eq!(session.http_read_view().authority_version, 0);
        assert_silent(&mut peer, "a refused push fans nothing").await;
        // A pull from version 0 answers every update the log holds past it.
        send_text(&mut peer, r#"{"type":"pull","version":0}"#.to_string()).await;
        assert_silent(&mut peer, "the log holds no update").await;
        server.abort();
    }

    #[tokio::test]
    async fn a_push_whose_inserted_line_holds_a_newline_is_malformed_and_applies_nothing() {
        assert_a_push_inserting_is_malformed("x\ny").await;
    }

    #[tokio::test]
    async fn a_push_whose_inserted_line_holds_a_carriage_return_is_malformed_and_applies_nothing() {
        assert_a_push_inserting_is_malformed("x\ry").await;
    }

    #[tokio::test]
    async fn epoch_pull_takes_the_same_field_as_a_resume() {
        let (_cfg, _root, state) = note_state();
        let (address, server) = serve(state).await;
        let (mut client, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut client,
            format!(r#"{{"type":"push","version":0,"updates":{APPEND_X}}}"#),
        )
        .await;
        next_texts(&mut client, 2).await;
        let caught_up =
            format!(r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#);

        // Naming no object: inside the log, the missed updates.
        send_text(&mut client, r#"{"type":"pull","version":0}"#.to_string()).await;
        assert_eq!(next_texts(&mut client, 1).await, [caught_up.as_str()]);

        // Naming this object: the same answer.
        send_text(
            &mut client,
            format!(r#"{{"type":"pull","version":0,"epoch":"{epoch}"}}"#),
        )
        .await;
        assert_eq!(next_texts(&mut client, 1).await, [caught_up.as_str()]);

        // Naming another object: a snapshot, whatever the version.
        send_text(
            &mut client,
            format!(r#"{{"type":"pull","version":0,"epoch":"{ANOTHER_EPOCH}"}}"#),
        )
        .await;
        let answer = next_frame(&mut client).await;
        assert_eq!(answer["type"], "snapshot", "{answer}");
        assert_eq!(answer["epoch"], epoch.as_str(), "{answer}");

        // At the current version a pull of this object has nothing to say.
        send_text(
            &mut client,
            format!(r#"{{"type":"pull","version":1,"epoch":"{epoch}"}}"#),
        )
        .await;
        assert_silent(&mut client, "a pull at the current version answers nothing").await;
        server.abort();
    }

    // ---- a push into a session in the removed state, over a real route ----

    /// Delete the note behind its session's back and let the session hear of
    /// it as the watcher's corroborated absence tells it: the session turns
    /// removed and fans `removed` to every socket attached.
    async fn remove_the_note(
        state: &Arc<AppState>,
        root: &std::path::Path,
    ) -> Arc<crate::path_gate::doc_sessions::DocSession> {
        let workspace = state.workspace.test_workspace().unwrap();
        let session = state.workspace.docs.get("a.md").expect("the session lives");
        std::fs::remove_file(root.join("a.md")).unwrap();
        let removed = WatchEvent::file(
            WatchKind::Removed,
            "a.md",
            chan_workspace::WorkspaceGeneration::default(),
        );
        state
            .workspace
            .docs
            .reconcile_event(&workspace, removed)
            .await;
        session.test_backdate_pending_removal();
        state.workspace.docs.reconcile_pending(&workspace).await;
        assert!(session.is_removed(), "fixture: the session is removed");
        session
    }

    /// The answer to the push a socket just sent: the frames before it, the
    /// first frame that answers a push (`push-ok`, `push-stale` or `error`),
    /// and after an `error` the close that follows it, by code and reason.
    async fn answer_to_push(client: &mut Client) -> (Vec<Value>, Value, Option<(u16, String)>) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let mut before = Vec::new();
        let answer = loop {
            let frame = next_frame(client).await;
            if matches!(
                frame["type"].as_str(),
                Some("push-ok" | "push-stale" | "push-failed" | "error")
            ) {
                break frame;
            }
            before.push(frame);
        };
        if answer["type"] != "error" {
            return (before, answer, None);
        }
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => {
                let close = Some((u16::from(frame.code), frame.reason.to_string()));
                (before, answer, close)
            }
            other => panic!("expected the policy close, got {other:?}"),
        }
    }

    /// The frames a socket hears until it is silent for 300 ms.
    async fn frames_until_quiet(client: &mut Client) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Some(text) = text_within(client, std::time::Duration::from_millis(300)).await {
            heard.push(serde_json::from_str(&text).expect("server frames are JSON"));
        }
        heard
    }

    /// What the note's session holds once a flush has run: whether it is
    /// removed, its text, its version and its file time, and whether a file
    /// is at the path.
    async fn after_a_flush(
        state: &Arc<AppState>,
        root: &std::path::Path,
        session: &Arc<crate::path_gate::doc_sessions::DocSession>,
    ) -> (bool, String, u64, Option<i64>, bool) {
        let workspace = state.workspace.test_workspace().unwrap();
        flush_session(session, &workspace, &SelfWrites::new()).await;
        let view = session.http_read_view();
        (
            session.is_removed(),
            view.content,
            view.authority_version,
            view.disk_mtime_ns,
            root.join("a.md").exists(),
        )
    }

    /// A page whose socket went down while it typed dials again, resuming at
    /// the version it confirmed with the object that issued it, and sends
    /// the edits it holds once the resumed answer opens: before it reads the
    /// `removed` that answer ends with, for another program deleted the file
    /// meanwhile. The session in the removed state refuses the push by that
    /// name and takes none of it: it stays removed with the text it let go
    /// and its version, nothing is written, and no file comes back.
    #[tokio::test]
    async fn a_resume_whose_edits_meet_a_removed_session_is_refused_as_removed() {
        let (_cfg, root, state) = note_state();
        let (address, server) = serve(state.clone()).await;
        let (first, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        // The socket goes down; the page keeps the edits typed meanwhile.
        drop(first);
        let session = remove_the_note(&state, root.path()).await;

        let mut page = dial_query(
            address,
            &format!("path=a.md&w=win-1&version=0&epoch={epoch}"),
        )
        .await;
        assert_eq!(next_texts(&mut page, 1).await, [HELLO]);
        let opening = next_frame(&mut page).await;
        assert_eq!(
            opening["type"], "updates",
            "fixture: the resume is answered from the log: {opening}"
        );
        send_text(
            &mut page,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let (_, answer, close) = answer_to_push(&mut page).await;
        assert_eq!(
            (
                answer["type"].as_str(),
                answer["reason"].as_str(),
                close,
                after_a_flush(&state, root.path(), &session).await,
            ),
            (
                Some("error"),
                Some("removed"),
                Some((1008, "removed".to_string())),
                (true, "one note\n".to_string(), 0, None, false),
            ),
            "(the answer, its reason, the close, and after a flush (removed, text, version, \
             file time, a file at the path)): {answer}"
        );
        server.abort();
    }

    /// A page types as another program deletes its file, and its push leaves
    /// before it reads the `removed` the session fanned: at the version it
    /// holds, and at a base another page's edit made stale before the
    /// removal. Each push is refused by that name whatever version it names,
    /// never answered as stale, applied in no part and fanned to no other
    /// page, and the session stays removed: nothing is written, and no file
    /// comes back.
    #[tokio::test]
    async fn a_push_into_a_removed_session_is_refused_as_removed() {
        let mut outcomes = Vec::new();
        for stale in [false, true] {
            let (_cfg, root, state) = note_state();
            let (address, server) = serve(state.clone()).await;
            let (mut page, snapshot) = attach_note(address).await;
            let (mut peer, _) = attach_note(address).await;
            let epoch = epoch_of(&snapshot);
            if stale {
                // The peer's edit lands and is written before the removal,
                // and the page pushes at the base it held before that edit.
                send_text(
                    &mut peer,
                    format!(
                        r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#
                    ),
                )
                .await;
                let (_, answer, _) = answer_to_push(&mut peer).await;
                assert_eq!(answer["type"], "push-ok", "fixture: {answer}");
                let session = state.workspace.docs.get("a.md").expect("the session lives");
                let workspace = state.workspace.test_workspace().unwrap();
                assert!(
                    flush_session(&session, &workspace, &SelfWrites::new()).await,
                    "fixture: the peer's edit is written"
                );
                frames_until_quiet(&mut page).await;
                frames_until_quiet(&mut peer).await;
            }
            let session = remove_the_note(&state, root.path()).await;

            send_text(
                &mut page,
                format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
            )
            .await;
            let (before, answer, close) = answer_to_push(&mut page).await;
            let heard = frames_until_quiet(&mut peer).await;
            let owned = |frames: &[Value]| -> Vec<String> {
                types(frames).into_iter().map(str::to_string).collect()
            };
            outcomes.push((
                stale,
                owned(&before),
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                close,
                owned(&heard),
                after_a_flush(&state, root.path(), &session).await,
            ));
            server.abort();
        }
        let refused = |stale: bool, text: &str, version: u64| {
            (
                stale,
                vec!["removed".to_string()],
                Some("error".to_string()),
                Some("removed".to_string()),
                Some((1008, "removed".to_string())),
                vec!["removed".to_string()],
                (true, text.to_string(), version, None, false),
            )
        };
        assert_eq!(
            outcomes,
            [
                refused(false, "one note\n", 0),
                refused(true, "one note\nx", 1)
            ],
            "(a stale base, what the page heard before the answer, the answer, its reason, \
             the close, what the other page heard, and after a flush (removed, text, \
             version, file time, a file at the path))"
        );
    }

    // ---- a push while a move holds the file, over a real route ------------

    /// A move of `from` to `to` through the tenant's router: its status.
    async fn post_move(state: Arc<AppState>, from: &str, to: &str) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let body = serde_json::json!({ "from": from, "to": to }).to_string();
        crate::router(state)
            .oneshot(
                axum::http::Request::post("/api/move")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// Whether `count` holders reach the lock of `path` within ten seconds:
    /// a dial that waits for a move counts beside the move.
    async fn path_lock_users_reach(state: &AppState, path: &str, count: usize) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.workspace.gate.test_users(path) < count {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        true
    }

    /// A page with no move of its own pushes while another page's move holds
    /// the file, between the move's write and its settle: the push is
    /// refused `moving`, a reason the page dials again on, and none of it is
    /// taken. The page's dial meets the move's fence and is not answered
    /// while the move waits at its gap; let go within the dial's deadline,
    /// the move ends and the dial meets the session as the move left it.
    /// Where the rename failed (another file has the name),
    /// that is the session at the path as it was, which takes the page's
    /// edit once; where it went through, a removed session, which refuses it
    /// `removed`, and the moved file lacks it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_while_a_move_holds_the_file_is_refused_moving_and_the_redial_meets_the_moves_end(
    ) {
        let mut outcomes = Vec::new();
        for rename_fails in [true, false] {
            let (_cfg, root, state) = note_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let _fallback = chan_workspace::move_hooks::force_class(
                workspace.root(),
                None,
                chan_workspace::MoveArm::Fallback,
            );
            let (address, server) = serve(state.clone()).await;
            let (mut page, snapshot) = attach_note(address).await;
            let epoch = epoch_of(&snapshot);
            let push =
                format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#);

            let (at, release) =
                crate::path_gate::http::files::move_gap_hold::hold(workspace.root(), "a.md");
            let moving = tokio::spawn(post_move(state.clone(), "a.md", "b.md"));
            assert!(
                matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(10), at).await,
                    Ok(Ok(()))
                ),
                "fixture: the move reaches its seam"
            );
            // An occupied destination at preflight refuses the move before
            // the source is marked. Race the exclusive rename itself.
            if rename_fails {
                workspace.write_text("b.md", "taken\n").unwrap();
            }
            send_text(&mut page, push.clone()).await;
            let (_, refusal, refusal_close) = answer_to_push(&mut page).await;
            let mut redial = dial_query(
                address,
                &format!("path=a.md&w=win-1&version=0&epoch={epoch}"),
            )
            .await;
            assert_eq!(next_texts(&mut redial, 1).await, [HELLO]);
            let answered_while_held =
                text_within(&mut redial, std::time::Duration::from_millis(200)).await;
            assert!(release.send(()).is_ok(), "fixture: the move lets go");
            let moved = tokio::time::timeout(std::time::Duration::from_secs(10), moving)
                .await
                .expect("the move is answered once its seam lets go")
                .unwrap();
            let opening = frames_until_quiet(&mut redial).await;
            send_text(&mut redial, push).await;
            let (_, answer, answer_close) = answer_to_push(&mut redial).await;
            let session = state.workspace.docs.get("a.md").expect("the session lives");
            flush_session(&session, &workspace, &SelfWrites::new()).await;
            let read = |path: &str| std::fs::read_to_string(root.path().join(path)).ok();
            outcomes.push((
                rename_fails,
                refusal,
                refusal_close,
                answered_while_held,
                moved,
                types(&opening)
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                answer_close,
                read("a.md"),
                read("b.md"),
            ));
            server.abort();
        }
        let refusal = serde_json::json!({
            "type": "error",
            "message": "the file is being moved; the edit was not applied and is sent again later",
            "reason": "moving",
        });
        let moving_close = Some((1008, "moving".to_string()));
        let opening = |removed: bool| {
            let mut types = vec!["updates", "conflict", "flush"];
            if removed {
                types.push("removed");
            }
            types.into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(
            outcomes,
            [
                (
                    true,
                    refusal.clone(),
                    moving_close.clone(),
                    None,
                    axum::http::StatusCode::CONFLICT,
                    opening(false),
                    Some("push-ok".to_string()),
                    None,
                    None,
                    Some("one note\nx".to_string()),
                    Some("taken\n".to_string()),
                ),
                (
                    false,
                    refusal,
                    moving_close,
                    None,
                    axum::http::StatusCode::OK,
                    opening(true),
                    Some("error".to_string()),
                    Some("removed".to_string()),
                    Some((1008, "removed".to_string())),
                    None,
                    Some("one note\n".to_string()),
                ),
            ],
            "(the rename fails, the answer to the push during the move, its close, a frame \
             the redial heard while the move held, the move, the redial's opening, the answer \
             to its push, its reason, its close, a.md and b.md after a flush)"
        );
    }

    /// Both dials meet a move whose renames hold the tenant's tree
    /// exclusive, on real sockets and the real clock. The move waits under
    /// its exclusive lease, the destination's name taken in its gap by
    /// another file: the page's push is refused `moving` at once, while a
    /// redial of the moving file and a dial of another file each hear their
    /// hello, then a `path-busy` error, then a 1008 close naming it, at the
    /// admission's deadline. Let go, the move answers 409, and a redial of
    /// each file attaches, the moving file's taking the page's push.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dials_while_a_moves_renames_hold_the_tree_hear_path_busy_and_attach_once_it_ends() {
        let ten = std::time::Duration::from_secs(10);
        let (_cfg, root, state) = note_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let _fallback = chan_workspace::move_hooks::force_class(
            workspace.root(),
            None,
            chan_workspace::MoveArm::Fallback,
        );
        workspace.write_text("other.md", "other\n").unwrap();
        let (address, server) = serve(state.clone()).await;
        let (mut page, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        let push =
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#);
        let (at_gap, gap) =
            crate::path_gate::http::files::move_gap_hold::hold(workspace.root(), "a.md");
        let (at_exclusive, exclusive) =
            crate::path_gate::http::files::move_exclusive_hold::hold(workspace.root(), "a.md");
        let moving = tokio::spawn(post_move(state.clone(), "a.md", "b.md"));
        assert!(
            matches!(tokio::time::timeout(ten, at_gap).await, Ok(Ok(()))),
            "fixture: the move reaches its gap"
        );
        workspace.write_text("b.md", "taken\n").unwrap();
        assert!(gap.send(()).is_ok(), "fixture: the move waits at its gap");
        assert!(
            matches!(tokio::time::timeout(ten, at_exclusive).await, Ok(Ok(()))),
            "fixture: the move reaches its exclusive lease"
        );
        let tree_exclusive = crate::path_gate::top_level(async {
            state
                .workspace
                .gate
                .try_admit(
                    crate::path_gate::Op::Flush,
                    state.workspace.gate.test_generation(),
                    "c.md",
                )
                .is_none()
        })
        .await
            && state.workspace.gate.test_users("a.md") == 1;
        let pushed = std::time::Instant::now();
        send_text(&mut page, push.clone()).await;
        let (_, refusal, refusal_close) = answer_to_push(&mut page).await;
        let refused_at_once = pushed.elapsed() < crate::path_gate::ADMISSION_WAIT;
        let dialed = std::time::Instant::now();
        let (redial, unrelated) = tokio::join!(
            whole_exchange(address, "a.md"),
            whole_exchange(address, "other.md")
        );
        let dials_waited = dialed.elapsed() >= crate::path_gate::ADMISSION_WAIT;
        assert!(
            exclusive.send(()).is_ok(),
            "fixture: the move waits under its lease"
        );
        let moved = tokio::time::timeout(ten, moving)
            .await
            .expect("the move is answered once its seam lets go")
            .unwrap();
        let mut again = dial_query(
            address,
            &format!("path=a.md&w=win-1&version=0&epoch={epoch}"),
        )
        .await;
        assert_eq!(next_texts(&mut again, 1).await, [HELLO]);
        let _opening = frames_until_quiet(&mut again).await;
        send_text(&mut again, push).await;
        let (_, answer, _) = answer_to_push(&mut again).await;
        let mut other = dial(address, "other.md").await;
        let other_opening = (next_frame(&mut other).await, next_frame(&mut other).await);
        server.abort();
        let frames = |texts: Vec<String>| {
            texts
                .iter()
                .map(|text| serde_json::from_str::<Value>(text).expect("server frames are JSON"))
                .collect::<Vec<_>>()
        };
        let busy = (
            vec![
                serde_json::json!({"type": "hello", "caps": ["durable-ack", "lineage"]}),
                serde_json::json!({"type": "error", "reason": "path-busy", "message": "path busy"}),
            ],
            Some((1008, "path-busy".to_string())),
        );
        assert_eq!(
            (
                tree_exclusive,
                (refusal["reason"].clone(), refusal_close, refused_at_once),
                (frames(redial.0), redial.1),
                (frames(unrelated.0), unrelated.1),
                dials_waited,
                moved,
                answer["type"].clone(),
                (
                    other_opening.0["type"].clone(),
                    other_opening.1["type"].clone()
                ),
                std::fs::read_to_string(root.path().join("b.md")).ok(),
            ),
            (
                true,
                (
                    serde_json::json!("moving"),
                    Some((1008, "moving".to_string())),
                    true
                ),
                busy.clone(),
                busy,
                true,
                axum::http::StatusCode::CONFLICT,
                serde_json::json!("push-ok"),
                (serde_json::json!("hello"), serde_json::json!("snapshot")),
                Some("taken\n".to_owned()),
            ),
            "(the tree exclusive at the move's lease, (the push's refusal, its close, at once), \
             (the redial of a.md's frames, its close), (the dial of other.md's frames, its \
             close), the dials waited the admission's deadline, the move, the answer to the \
             page's push on a redial of a.md, the opening of a dial of other.md, b.md)"
        );
    }

    #[test]
    fn recovery_persistence_stays_off_ack_path_and_never_rejects_mutation() {
        let scene = include_str!("scene.rs");
        let files = include_str!("../http/files.rs");
        let ack_path_write = ["persist", "recovery"].join("_");
        assert!(!scene.contains("\"recovery-write\""));
        assert!(!scene.contains(&ack_path_write));
        assert!(!files.contains("persist document conflict resolution"));
        assert!(!files.contains("persist scene conflict resolution"));
    }

    /// A push whose step's outcome the store does not know is answered
    /// `not-recorded` on the wire with a message that says the edit may or
    /// may not be in the store and was not applied, then the store's error,
    /// and its socket closed; nothing of it is applied.
    #[tokio::test]
    async fn a_not_recorded_answer_tells_the_page_what_is_known_and_the_stores_error() {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let (_cfg, _root, state) = note_state();
        let root = state
            .workspace
            .test_workspace()
            .unwrap()
            .editor_sessions()
            .unwrap()
            .root()
            .to_path_buf();
        let failed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&failed);
        let _failing = stages::observe(move |at, named, reached| {
            if at == root.as_path()
                && named == "v1/documents/a.md.json"
                && reached == Stage::PublishEnd
            {
                counted.fetch_add(1, Ordering::SeqCst);
                return Err(std::io::Error::other("the record's directory sync failed"));
            }
            Ok(())
        });
        let (address, server) = serve(state.clone()).await;
        let (mut page, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        send_text(
            &mut page,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let (_, answer, close) = answer_to_push(&mut page).await;
        let message = answer["message"].as_str().unwrap_or_default();
        let text = state
            .workspace
            .docs
            .get("a.md")
            .map(|session| session.http_read_view().content);
        assert_eq!(
            (
                failed.load(Ordering::SeqCst),
                answer["reason"].as_str(),
                message
                    .starts_with("the edit may or may not be in the store; it was not applied: "),
                message.contains("the record's directory sync failed"),
                close,
                text.as_deref()
            ),
            (
                1,
                Some("not-recorded"),
                true,
                true,
                Some((1008, "not-recorded".to_string())),
                Some("one note\n")
            ),
            "(the failed sync, the reason, the words of an outcome not known, the store's error \
             told, the close, the session's text): {answer}"
        );
        server.abort();
    }

    /// A push the editor-session store cannot record is answered
    /// `not-recorded` and its socket closed, and nothing of it is applied:
    /// the session's text is the one before it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_push_the_store_cannot_record_is_refused_not_recorded_and_closed() {
        use std::os::unix::fs::PermissionsExt;
        /// Gives the record directory its mode back, however the test ends.
        struct Writable(std::path::PathBuf);
        impl Drop for Writable {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let (_cfg, _root, state) = note_state();
        let records = state
            .workspace
            .test_workspace()
            .unwrap()
            .paths()
            .editor_sessions
            .join("v1/documents");
        std::fs::create_dir_all(&records).unwrap();
        let (address, server) = serve(state.clone()).await;
        let (mut page, snapshot) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _writable = Writable(records.clone());
        if std::fs::write(records.join("probe"), b"").is_ok() {
            eprintln!("SKIPPED: this process writes into a 0o555 directory");
            server.abort();
            return;
        }
        send_text(
            &mut page,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let (_, answer, close) = answer_to_push(&mut page).await;
        let text = state
            .workspace
            .docs
            .get("a.md")
            .map(|session| session.http_read_view().content);
        assert_eq!(
            (
                answer["type"].as_str(),
                answer["reason"].as_str(),
                close,
                text.as_deref()
            ),
            (
                Some("error"),
                Some("not-recorded"),
                Some((1008, "not-recorded".to_string())),
                Some("one note\n")
            ),
            "(the answer, its reason, the close, the session's text): {answer}"
        );
        server.abort();
    }

    /// What a `hello`'s `durable-ack` promises, at the socket: while the
    /// editor-session store holds a push's record step, the record written
    /// and its publication not yet answered, the pushing socket hears
    /// neither the echo nor a `push-ok`, and another socket of the document
    /// no update: neither hears anything. Once the step is let go, the
    /// pushing socket hears the echo and its `push-ok`, and the other socket
    /// the update.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_push_is_echoed_and_answered_only_once_its_record_step_is_durable() {
        use chan_workspace::sidecar_store::stages::{self, Stage};
        let (_cfg, _root, state) = note_state();
        let root = state
            .workspace
            .test_workspace()
            .unwrap()
            .editor_sessions()
            .unwrap()
            .root()
            .to_path_buf();
        let (address, server) = serve(state.clone()).await;
        let (mut page, snapshot) = attach_note(address).await;
        let (mut peer, _) = attach_note(address).await;
        let epoch = epoch_of(&snapshot);
        // Hold the note's first record publication at its end, the record
        // renamed over its name and synced, until the test lets go, or for
        // ten seconds, so a test that never lets go still ends.
        let (entered_tx, entered) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (entered_tx, released) = (
            std::sync::Mutex::new(Some(entered_tx)),
            std::sync::Mutex::new(released),
        );
        let _holding = stages::observe(move |at, named, reached| {
            if at != root.as_path()
                || named != "v1/documents/a.md.json"
                || reached != Stage::PublishEnd
            {
                return Ok(());
            }
            let first = entered_tx.lock().unwrap().take();
            if let Some(entered_tx) = first {
                let _ = entered_tx.send(());
                let _ = released
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10));
            }
            Ok(())
        });
        send_text(
            &mut page,
            format!(r#"{{"type":"push","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#),
        )
        .await;
        let held = matches!(
            tokio::time::timeout(std::time::Duration::from_secs(10), entered).await,
            Ok(Ok(()))
        );
        let (page_heard, peer_heard) =
            tokio::join!(frames_until_quiet(&mut page), frames_until_quiet(&mut peer));
        assert_eq!(
            (held, page_heard, peer_heard),
            (true, vec![], vec![]),
            "(the step is held, what the pushing socket and the other socket hear while it is)"
        );

        let _ = release.send(());
        let (before, answer, close) = answer_to_push(&mut page).await;
        let update = next_frame(&mut peer).await;
        let text = state
            .workspace
            .docs
            .get("a.md")
            .map(|session| session.http_read_view().content);
        let echo: Value = serde_json::from_str(&format!(
            r#"{{"type":"updates","version":0,"epoch":"{epoch}","updates":{APPEND_X}}}"#
        ))
        .unwrap();
        assert_eq!(
            (before, answer, close, update, text.as_deref()),
            (
                vec![echo.clone()],
                serde_json::json!({"type": "push-ok", "version": 1, "epoch": epoch}),
                None,
                echo,
                Some("one note\nx")
            ),
            "(once the step is let go: the pushing socket's frames before its answer, the \
             answer, a close, the other socket's update, the session's text)"
        );
        server.abort();
    }

    /// The HTTP twin of one socket exchange, `POST /api/doc/sync`, through
    /// the tenant's whole router.
    mod sync {
        use super::*;
        use axum::http::StatusCode;
        use serde_json::json;

        mod moves;

        /// The frames of a sync's answer.
        fn frames(answer: &Value) -> Vec<Value> {
            answer["frames"].as_array().cloned().unwrap_or_default()
        }

        /// The types of `frames`, in order.
        fn kinds(frames: &[Value]) -> Vec<String> {
            frames
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or_default().to_string())
                .collect()
        }

        /// The hex SHA-256 of `text`, a named base's hash.
        fn sha(text: &str) -> String {
            use sha2::Digest;
            format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
        }

        /// The `hello` every exchange opens with.
        fn hello() -> Value {
            json!({"type": "hello", "caps": ["durable-ack", "lineage"]})
        }

        /// `body` with `field` set to `value`.
        fn with(mut body: Value, field: &str, value: Value) -> Value {
            body[field] = value;
            body
        }

        /// A sync of client `c1` on the note, resumed at `version` of `epoch`
        /// over `text`.
        pub(super) fn at(epoch: &str, version: u64, text: &str) -> Value {
            json!({
                "path": "a.md", "w": "win-1", "client": "c1",
                "epoch": epoch, "version": version, "base_sha256": sha(text),
            })
        }

        /// A push of client `c1` at `version` of `epoch`: one update numbered
        /// `seq` of `changes`.
        pub(super) fn push(epoch: &str, version: u64, seq: u64, changes: Value) -> Value {
            json!({
                "type": "push", "version": version, "epoch": epoch,
                "updates": [{"clientID": "c1", "seq": seq, "changes": changes}],
            })
        }

        /// A first sync of client `c0` on the note: the id of its history and
        /// its file's time.
        pub(super) async fn opened(state: &Arc<AppState>) -> (String, Value) {
            let (status, answer) =
                post_sync(state, json!({"path": "a.md", "w": "win-1", "client": "c0"})).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "fixture: the opening sync: {answer}"
            );
            let snapshot = frames(&answer)
                .get(1)
                .cloned()
                .expect("fixture: a snapshot after the hello");
            (epoch_of(&snapshot), snapshot["mtime_ns"].clone())
        }

        /// The note's text as its session holds it.
        fn text(state: &AppState) -> String {
            state
                .workspace
                .docs
                .get("a.md")
                .expect("the note's session")
                .http_read_view()
                .content
        }

        /// A bound no held exchange runs out of: the answer limit of an
        /// exchange a test holds, and the record deadline of a push a test
        /// lets go late.
        const HELD: Duration = Duration::from_secs(600);

        /// The route's exchange of `body`, past the extractor, in the gate's
        /// generation read at the call, owing its answer within
        /// `answer_limit`: the status and the answer's body.
        async fn sync_within(
            state: &Arc<AppState>,
            body: Value,
            answer_limit: Duration,
        ) -> (StatusCode, Value) {
            let body: SyncBody = serde_json::from_value(body).expect("fixture: a sync body");
            let response = crate::path_gate::top_level(doc_sync(
                Arc::clone(state),
                body,
                answer_limit,
                state.workspace.gate.test_generation(),
            ))
            .await;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let answer = serde_json::from_slice(&bytes).expect("the sync route answers JSON");
            (status, answer)
        }

        /// Whether `session` comes to hold `count` attachments within ten
        /// seconds, for an exchange that tells nothing when it ends.
        async fn attachments_reach(
            session: &crate::path_gate::doc_sessions::DocSession,
            count: usize,
        ) -> bool {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while session.attach_count() != count {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            true
        }

        /// An attach alone is answered with what a socket opens with, the
        /// `hello` and a named snapshot, and with `flush` the flush state
        /// after them. The temporary attachment is gone by the answer, so a
        /// second sync of the same client ends no attachment of the first.
        #[tokio::test]
        async fn an_attach_alone_answers_the_hello_and_a_snapshot_and_leaves_no_attachment() {
            let (_cfg, _root, state) = note_state();
            let attach = json!({"path": "a.md", "w": "win-1", "client": "c1"});
            let (status, answer) = post_sync(&state, attach.clone()).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let first = frames(&answer);
            let snapshot = first.get(1).cloned().unwrap_or_default();
            let epoch = epoch_of(&snapshot);
            assert_eq!(
                first,
                vec![
                    hello(),
                    json!({
                        "type": "snapshot", "path": "a.md", "version": 0, "epoch": epoch,
                        "doc": "one note\n", "dirty": false, "conflicted": false,
                        "mtime_ns": snapshot["mtime_ns"], "size": 9, "cursors": [],
                        "reset": "first", "landed": 0,
                    }),
                ],
            );
            assert!(snapshot["mtime_ns"].is_string(), "{snapshot}");
            let session = state
                .workspace
                .docs
                .get("a.md")
                .expect("the sync loads the note");
            assert_eq!(
                session.attach_count(),
                0,
                "the first sync's attachment is gone"
            );
            let (status, answer) = post_sync(&state, with(attach, "flush", json!(true))).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let second = frames(&answer);
            assert_eq!(kinds(&second), ["hello", "snapshot", "flush"], "{answer}");
            assert_eq!(
                second[2],
                json!({"type": "flush", "dirty": false, "mtime_ns": snapshot["mtime_ns"], "size": 9}),
            );
            assert_eq!(
                session.attach_count(),
                0,
                "the second sync's attachment is gone"
            );
        }

        /// A push at the head is attempted after the resume's answer: the
        /// `updates` it opens with, the conflict and flush state, then the
        /// push's own echo and its `push-ok`. The push's number is the
        /// client's receipt, and with `flush` the last frame is the flush
        /// that wrote it.
        #[tokio::test]
        async fn a_push_at_the_head_is_answered_after_the_resume_and_its_echo() {
            let (_cfg, root, state) = note_state();
            let (epoch, token) = opened(&state).await;
            let edit = push(&epoch, 0, 1, json!([9, [0, "x"]]));
            let body = with(at(&epoch, 0, "one note\n"), "push", edit.clone());
            let (status, answer) = post_sync(&state, body).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(
                frames(&answer),
                vec![
                    hello(),
                    json!({"type": "updates", "version": 0, "epoch": epoch, "updates": []}),
                    json!({"type": "conflict", "active": false}),
                    json!({"type": "flush", "dirty": false, "mtime_ns": token, "size": 9}),
                    json!({"type": "updates", "version": 0, "epoch": epoch, "updates": edit["updates"]}),
                    json!({"type": "push-ok", "version": 1, "epoch": epoch}),
                ],
            );
            let reset = with(at(&epoch, 1, "one note\nx"), "snapshot", json!(1));
            let (status, answer) = post_sync(&state, reset).await;
            let snapshot = frames(&answer).get(1).cloned().unwrap_or_default();
            assert_eq!(
                (
                    status,
                    &snapshot["reset"],
                    &snapshot["landed"],
                    &snapshot["version"]
                ),
                (StatusCode::OK, &json!("gap"), &json!(1), &json!(1)),
                "the receipt names the push's number: {answer}"
            );
            let next = push(&epoch, 1, 2, json!([10, [0, "y"]]));
            let body = with(
                with(at(&epoch, 1, "one note\nx"), "push", next),
                "flush",
                json!(true),
            );
            let (status, answer) = post_sync(&state, body).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "updates", "push-ok", "flush"],
                "{answer}"
            );
            assert_eq!(
                heard[3]["dirty"], true,
                "the resume's flush state: {answer}"
            );
            assert_eq!(
                (
                    &heard[6]["dirty"],
                    &heard[6]["size"],
                    heard[6]["mtime_ns"].is_string()
                ),
                (&json!(false), &json!(11), true),
                "the forced flush: {answer}"
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join("a.md")).unwrap(),
                "one note\nxy"
            );
        }

        /// A push a peer's commit made stale is answered `push-stale` and none
        /// of it is taken. Neither a stale push nor a reset answer keeps the
        /// forced flush from following.
        #[tokio::test]
        async fn a_stale_push_and_a_reset_answer_are_still_followed_by_the_forced_flush() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let peer = state
                .workspace
                .docs
                .attach(&workspace, "a.md", "peer", None)
                .await
                .unwrap();
            peer.push(
                Ok(&workspace),
                0,
                Some(&epoch),
                vec![UpdateJson {
                    client_id: "p".to_string(),
                    changes: serde_json::from_value(json!([9, [0, "y"]])).unwrap(),
                }],
            )
            .await
            .expect("fixture: the peer's push commits");
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let (status, answer) = post_sync(&state, body).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                [
                    "hello",
                    "updates",
                    "conflict",
                    "flush",
                    "push-stale",
                    "flush"
                ],
                "{answer}"
            );
            assert_eq!(heard[1]["updates"][0]["clientID"], "p", "{answer}");
            assert_eq!(
                heard[4],
                json!({"type": "push-stale", "version": 1, "epoch": epoch})
            );
            assert_eq!(heard[5]["dirty"], false, "{answer}");
            assert_eq!(text(&state), "one note\ny");
            assert_eq!(
                std::fs::read_to_string(root.path().join("a.md")).unwrap(),
                "one note\ny"
            );
            for (what, body, reset) in [
                (
                    "another history",
                    at(ANOTHER_EPOCH, 0, "one note\n"),
                    "lineage",
                ),
                (
                    "a forced snapshot at the head",
                    with(at(&epoch, 1, "one note\ny"), "snapshot", json!(1)),
                    "gap",
                ),
            ] {
                let (status, answer) = post_sync(&state, with(body, "flush", json!(true))).await;
                let heard = frames(&answer);
                assert_eq!(status, StatusCode::OK, "{what}: {answer}");
                assert_eq!(kinds(&heard), ["hello", "snapshot", "flush"], "{what}");
                assert_eq!(heard[1]["reset"], reset, "{what}: {answer}");
                assert_eq!(heard[2]["dirty"], false, "{what}: {answer}");
            }
        }

        /// A body no exchange can start from is refused 400 before the
        /// registry is asked for its path: no session loads, where the same
        /// attach without the refused field loads one.
        #[tokio::test]
        async fn a_body_no_exchange_starts_from_is_refused_400_before_the_registry_is_asked() {
            let (_cfg, _root, state) = note_state();
            let attach = json!({"path": "a.md", "w": "win-1", "client": "c1"});
            let base = at(ANOTHER_EPOCH, 0, "one note\n");
            let head = push(ANOTHER_EPOCH, 0, 1, json!([9, [0, "x"]]));
            for (what, body) in [
                ("another root", with(attach.clone(), "root", json!("draft"))),
                ("a draft id", with(attach.clone(), "draft_id", json!("d1"))),
                (
                    "a draft id beside the workspace root",
                    with(
                        with(attach.clone(), "root", json!("workspace")),
                        "draft_id",
                        json!("d1"),
                    ),
                ),
                ("snapshot 2", with(attach.clone(), "snapshot", json!(2))),
                ("snapshot 0", with(attach.clone(), "snapshot", json!(0))),
                (
                    "an epoch alone",
                    with(attach.clone(), "epoch", json!(ANOTHER_EPOCH)),
                ),
                ("a version alone", with(attach.clone(), "version", json!(0))),
                (
                    "a hash alone",
                    with(attach.clone(), "base_sha256", json!(sha("one note\n"))),
                ),
                (
                    "a hash beside a version alone",
                    with(
                        with(attach.clone(), "version", json!(0)),
                        "base_sha256",
                        json!(sha("one note\n")),
                    ),
                ),
                (
                    "a negative time",
                    with(attach.clone(), "mtime_ns", json!("-1")),
                ),
                (
                    "a time past a 64-bit integer",
                    with(attach.clone(), "mtime_ns", json!("9223372036854775808")),
                ),
                (
                    "a time with a sign",
                    with(attach.clone(), "mtime_ns", json!("+1")),
                ),
                ("an empty time", with(attach.clone(), "mtime_ns", json!(""))),
                (
                    "a fractional time",
                    with(attach.clone(), "mtime_ns", json!("1.5")),
                ),
                (
                    "a push beside a forced snapshot",
                    with(
                        with(base.clone(), "snapshot", json!(1)),
                        "push",
                        head.clone(),
                    ),
                ),
                (
                    "a push with no base",
                    with(attach.clone(), "push", head.clone()),
                ),
            ] {
                let (status, answer) = post_sync(&state, body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {answer}");
                assert!(
                    answer["error"]
                        .as_str()
                        .is_some_and(|error| !error.is_empty()),
                    "{what}: {answer}"
                );
                assert!(
                    state.workspace.docs.get("a.md").is_none(),
                    "{what}: the registry was asked for the path"
                );
            }
            let (status, answer) = post_sync(
                &state,
                with(attach, "mtime_ns", json!("1700000000000000000")),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(
                state.workspace.docs.get("a.md").is_some(),
                "fixture: the attach the refusals stand for loads the note"
            );
        }

        /// A push whose header names another base, another frame or no frame
        /// at all is refused 400 before the attach, here one whose base is
        /// above the head, which would rotate the history: it does not. The
        /// same request with the request's own header rotates it, and the
        /// push is skipped on that reset.
        #[tokio::test]
        async fn a_push_header_off_the_requests_base_is_refused_400_before_a_lost_base_rotates() {
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let session = state.workspace.docs.get("a.md").unwrap();
            let lost = at(&epoch, 5, "one note\n");
            let head = push(&epoch, 5, 1, json!([9, [0, "x"]]));
            let mut no_epoch = head.clone();
            no_epoch.as_object_mut().unwrap().remove("epoch");
            let mut no_type = head.clone();
            no_type.as_object_mut().unwrap().remove("type");
            for (what, header) in [
                ("another version", with(head.clone(), "version", json!(4))),
                (
                    "another epoch",
                    with(head.clone(), "epoch", json!(ANOTHER_EPOCH)),
                ),
                ("no epoch", no_epoch),
                ("another type", with(head.clone(), "type", json!("pull"))),
                ("no type", no_type),
                (
                    "a version as a string",
                    with(head.clone(), "version", json!("5")),
                ),
                ("an array", json!(["push", 5, epoch])),
                ("a string", json!("push")),
                ("a number", json!(5)),
            ] {
                let (status, answer) = post_sync(&state, with(lost.clone(), "push", header)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {answer}");
                assert_eq!(session.epoch(), epoch, "{what}: the history rotated");
            }
            assert_eq!(session.attach_count(), 0);
            let (status, answer) = post_sync(&state, with(lost, "push", head)).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(kinds(&heard), ["hello", "snapshot"], "{answer}");
            assert_eq!(heard[1]["reset"], "lost", "{answer}");
            assert_ne!(session.epoch(), epoch, "fixture: the lost base rotates");
            assert_eq!(text(&state), "one note\n");
        }

        /// Pushes of client `c1` at `version` of `epoch` whose `updates` is
        /// not an array, each named: missing, null, a string, an object and a
        /// number.
        fn updates_not_an_array(epoch: &str, version: u64) -> Vec<(&'static str, Value)> {
            let head = push(epoch, version, 1, json!([9, [0, "x"]]));
            let mut missing = head.clone();
            missing.as_object_mut().unwrap().remove("updates");
            vec![
                ("no updates", missing),
                ("null updates", with(head.clone(), "updates", Value::Null)),
                ("a string", with(head.clone(), "updates", json!("bad"))),
                ("an object", with(head.clone(), "updates", json!({}))),
                ("a number", with(head, "updates", json!(7))),
            ]
        }

        /// A push whose `updates` is not an array is refused 400 before the
        /// attach: at a base above the head, which would rotate the history,
        /// it does not, and at the head a live attachment of the same client,
        /// which the attach would supersede, stands.
        #[tokio::test]
        async fn a_push_whose_updates_are_not_an_array_is_refused_400_before_a_lost_base_rotates() {
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let session = state.workspace.docs.get("a.md").unwrap();
            let live = state
                .workspace
                .docs
                .attach_wire(&workspace, "a.md", "win-2", None, Some("c1"), None, false)
                .await
                .unwrap();
            for (base, version) in [("a lost base", 5), ("the head", 0)] {
                for (what, header) in updates_not_an_array(&epoch, version) {
                    let body = with(at(&epoch, version, "one note\n"), "push", header);
                    let (status, answer) = post_sync(&state, body).await;
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{base}, {what}: {answer}");
                    assert_eq!(
                        session.epoch(),
                        epoch,
                        "{base}, {what}: the history rotated"
                    );
                }
            }
            assert!(!live.terminated(), "the live attachment was ended");
            assert_eq!(session.attach_count(), 1, "the live attachment's alone");
            assert_eq!(text(&state), "one note\n");
        }

        /// A push whose `updates` is not an array, on a path no session holds,
        /// is refused 400 before the registry is asked for the path: none
        /// loads.
        #[tokio::test]
        async fn a_push_whose_updates_are_not_an_array_is_refused_400_and_loads_no_session() {
            let (_cfg, _root, state) = note_state();
            for (what, header) in updates_not_an_array(ANOTHER_EPOCH, 0) {
                let body = with(at(ANOTHER_EPOCH, 0, "one note\n"), "push", header);
                let (status, answer) = post_sync(&state, body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {answer}");
                assert!(
                    state.workspace.docs.get("a.md").is_none(),
                    "{what}: the registry was asked for the path"
                );
            }
        }

        /// The check before the attach reads that `updates` is an array, not
        /// what it holds: a push whose one element is no update passes it,
        /// ends a resume's answer with `malformed-frame` and no flush, and is
        /// skipped undecoded on a reset.
        #[tokio::test]
        async fn a_push_whose_updates_array_holds_no_update_passes_the_check_before_the_attach() {
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let undecodable = |epoch: &str| {
                with(
                    push(epoch, 0, 1, json!([9, [0, "x"]])),
                    "updates",
                    json!([7]),
                )
            };
            let resume = with(
                with(at(&epoch, 0, "one note\n"), "push", undecodable(&epoch)),
                "flush",
                json!(true),
            );
            let (status, answer) = post_sync(&state, resume).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "error"],
                "{answer}"
            );
            assert_eq!(heard[4]["reason"], "malformed-frame", "{answer}");
            let reset = with(
                at(ANOTHER_EPOCH, 0, "one note\n"),
                "push",
                undecodable(ANOTHER_EPOCH),
            );
            let (status, answer) = post_sync(&state, reset).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(kinds(&heard), ["hello", "snapshot"], "{answer}");
            assert_eq!(heard[1]["reset"], "lineage", "{answer}");
            assert_eq!(text(&state), "one note\n");
        }

        /// The framework's refusals of a body stand: a field of the wrong type
        /// or a missing one 422, a body that is not JSON 400, and another media
        /// type or none 415.
        #[tokio::test]
        async fn a_mistyped_body_is_refused_422_one_not_json_400_another_media_type_415() {
            let (_cfg, _root, state) = note_state();
            let attach = json!({"path": "a.md", "w": "win-1", "client": "c1"});
            for (what, body) in [
                (
                    "a time as a number",
                    with(attach.clone(), "mtime_ns", json!(1)),
                ),
                (
                    "flush as a string",
                    with(attach.clone(), "flush", json!("true")),
                ),
                (
                    "a version as a string",
                    with(attach.clone(), "version", json!("0")),
                ),
                (
                    "a snapshot as a string",
                    with(attach.clone(), "snapshot", json!("1")),
                ),
                ("a holder as a number", with(attach.clone(), "h", json!(1))),
                ("no client", json!({"path": "a.md", "w": "win-1"})),
                ("no window", json!({"path": "a.md", "client": "c1"})),
            ] {
                let (status, answer) = post_sync(&state, body).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {answer}");
            }
            for (what, content_type, body, refused) in [
                (
                    "not JSON",
                    Some("application/json"),
                    "{".to_string(),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    "another media type",
                    Some("text/plain"),
                    attach.to_string(),
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                ),
                (
                    "no media type",
                    None,
                    attach.to_string(),
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                ),
            ] {
                let (status, answer) = post_sync_raw(&state, content_type, body).await;
                assert_eq!(status, refused, "{what}: {answer}");
            }
            assert!(state.workspace.docs.get("a.md").is_none());
        }

        /// The route's body limit is 64 MiB, inclusive: an attach padded to
        /// exactly that length with JSON whitespace is taken, and one byte
        /// more is refused 413.
        #[tokio::test]
        async fn a_body_of_64_mib_is_taken_and_one_byte_more_is_refused_413() {
            const LIMIT: usize = 64 * 1024 * 1024;
            let (_cfg, _root, state) = note_state();
            let padded = |len: usize| {
                let head = r#"{"path":"a.md","w":"win-1","client":"c1""#;
                format!("{head}{}}}", " ".repeat(len - head.len() - 1))
            };
            let at_limit = padded(LIMIT);
            assert_eq!(at_limit.len(), LIMIT, "fixture: the body's length");
            let (status, answer) = post_sync_raw(&state, Some("application/json"), at_limit).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(kinds(&frames(&answer)), ["hello", "snapshot"], "{answer}");
            let past = padded(LIMIT + 1);
            assert_eq!(past.len(), LIMIT + 1, "fixture: the body's length");
            let (status, answer) = post_sync_raw(&state, Some("application/json"), past).await;
            assert_eq!(
                (status, answer),
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({"error": "the request body is too large"})
                )
            );
        }

        /// On a resume, a push whose changes break the grammar ends the answer
        /// with `malformed-frame`, in the socket's words, and one whose number
        /// is invalid with `bad-seq`; no flush follows either and nothing is
        /// taken. On a reset the push is skipped undecoded.
        #[tokio::test]
        async fn a_malformed_or_misnumbered_push_ends_the_answer_with_its_error_and_no_flush() {
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let resume = with(at(&epoch, 0, "one note\n"), "flush", json!(true));
            for (what, seq, line, reason) in [
                (
                    "a line feed in an insert",
                    json!(1),
                    "x\ny",
                    "malformed-frame",
                ),
                (
                    "a carriage return in an insert",
                    json!(1),
                    "x\ry",
                    "malformed-frame",
                ),
                ("a number of zero", json!(0), "x", "bad-seq"),
                ("a number as a string", json!("1"), "x", "bad-seq"),
            ] {
                let header = json!({
                    "type": "push", "version": 0, "epoch": epoch,
                    "updates": [{"clientID": "c1", "seq": seq, "changes": [9, [0, line]]}],
                });
                let (status, answer) =
                    post_sync(&state, with(resume.clone(), "push", header)).await;
                assert_eq!(status, StatusCode::OK, "{what}: {answer}");
                let heard = frames(&answer);
                assert_eq!(
                    kinds(&heard),
                    ["hello", "updates", "conflict", "flush", "error"],
                    "{what}: {answer}"
                );
                assert_eq!(heard[4]["reason"], reason, "{what}: {answer}");
                if reason == "malformed-frame" {
                    assert!(
                        heard[4]["message"]
                            .as_str()
                            .is_some_and(|message| message.starts_with("invalid doc frame: ")),
                        "{what}: {answer}"
                    );
                }
                assert_eq!(text(&state), "one note\n", "{what}");
            }
            let reset = with(
                at(ANOTHER_EPOCH, 0, "one note\n"),
                "push",
                json!({
                    "type": "push", "version": 0, "epoch": ANOTHER_EPOCH,
                    "updates": [{"clientID": "c1", "seq": 1, "changes": [9, [0, "x\ny"]]}],
                }),
            );
            let (status, answer) = post_sync(&state, reset).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(kinds(&heard), ["hello", "snapshot"], "{answer}");
            assert_eq!(heard[1]["reset"], "lineage", "{answer}");
            assert_eq!(text(&state), "one note\n");
        }

        /// A dial the attach refuses is answered 200 with the hello and the
        /// refusal as the socket hears them, whatever `flush` asks: a full
        /// base with no hash or a malformed one, an invalid client, a missing
        /// file and a document too large to keep a record of. The route never
        /// answers 404.
        #[tokio::test]
        async fn an_attach_refusal_is_the_answers_last_frame_and_a_missing_file_is_one() {
            let (_cfg, root, state) = note_state();
            std::fs::write(root.path().join("big.md"), "\u{1}".repeat(5 * 1024 * 1024)).unwrap();
            let named = |path: &str| json!({"path": path, "w": "win-1", "client": "c1"});
            let full = with(
                with(named("a.md"), "epoch", json!(ANOTHER_EPOCH)),
                "version",
                json!(0),
            );
            for (what, body, reason) in [
                ("a full base with no hash", full.clone(), "attach-failed"),
                (
                    "a full base with a malformed hash",
                    with(full.clone(), "base_sha256", json!("xyz")),
                    "attach-failed",
                ),
                (
                    "a full base with a hash that is not hex",
                    with(full.clone(), "base_sha256", json!("z".repeat(64))),
                    "attach-failed",
                ),
                (
                    "an invalid client",
                    with(named("a.md"), "client", json!("a.b")),
                    "attach-failed",
                ),
                ("a missing file", named("missing.md"), "attach-failed"),
                ("a document too large", named("big.md"), "doc-too-large"),
            ] {
                let (status, answer) = post_sync(&state, with(body, "flush", json!(true))).await;
                assert_eq!(status, StatusCode::OK, "{what}: {answer}");
                let heard = frames(&answer);
                assert_eq!(kinds(&heard), ["hello", "error"], "{what}: {answer}");
                assert_eq!(heard[0], hello(), "{what}");
                assert_eq!(heard[1]["reason"], reason, "{what}: {answer}");
            }
        }

        /// With no workspace a sync the attach could take is answered 503,
        /// in the words of the missing workspace, and no frame.
        #[tokio::test]
        async fn a_sync_with_no_workspace_is_answered_503() {
            let state = crate::state::test_support::make_test_state(false);
            let (status, answer) = post_sync(
                &state,
                json!({"path": "a.md", "w": "win-1", "client": "c1", "flush": true}),
            )
            .await;
            assert_eq!(
                (status, answer),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": "workspace cell missing outside a reset or import window"})
                )
            );
        }

        /// A dial the attach can never take is refused as on the socket,
        /// before the workspace is looked at: with no workspace, an invalid
        /// client or a full base with no valid hash is 200 with the hello and
        /// `attach-failed`.
        #[tokio::test]
        async fn a_permanent_refusal_comes_before_a_missing_workspace() {
            let state = crate::state::test_support::make_test_state(false);
            for (what, body) in [
                (
                    "an invalid client",
                    json!({"path": "a.md", "w": "win-1", "client": "a.b"}),
                ),
                (
                    "a full base with no hash",
                    json!({
                        "path": "a.md", "w": "win-1", "client": "c1",
                        "epoch": ANOTHER_EPOCH, "version": 0,
                    }),
                ),
            ] {
                let (status, answer) = post_sync(&state, body).await;
                assert_eq!(status, StatusCode::OK, "{what}: {answer}");
                let heard = frames(&answer);
                assert_eq!(kinds(&heard), ["hello", "error"], "{what}: {answer}");
                assert_eq!(heard[1]["reason"], "attach-failed", "{what}: {answer}");
            }
        }

        /// A push the editor-session store does not record is answered
        /// `push-failed` as the answer's last frame, with no flush after it,
        /// and none of it is taken.
        #[tokio::test]
        async fn a_push_the_store_does_not_record_ends_the_answer_push_failed_with_no_flush() {
            use chan_workspace::sidecar_store::stages::{self, Stage};
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let store = state
                .workspace
                .test_workspace()
                .unwrap()
                .editor_sessions()
                .unwrap()
                .root()
                .to_path_buf();
            let failed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&failed);
            let _failing = stages::observe(move |at, named, reached| {
                if at == store.as_path()
                    && named == "v1/documents/a.md.json"
                    && reached == Stage::PublishEnd
                {
                    counted.fetch_add(1, Ordering::SeqCst);
                    return Err(std::io::Error::other("the record's directory sync failed"));
                }
                Ok(())
            });
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let (status, answer) = post_sync(&state, body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "push-failed"],
                "{answer}"
            );
            assert_eq!(
                (&heard[4]["version"], &heard[4]["epoch"]),
                (&json!(0), &json!(epoch)),
                "{answer}"
            );
            assert!(
                failed.load(Ordering::SeqCst) >= 1,
                "fixture: the store failed"
            );
            assert_eq!(text(&state), "one note\n");
            // The same request again while the fault stands: its attach finds
            // the record slot unsettled and the repair at arrival fails on the
            // same fault, so the named attach asks for a retry.
            let (status, again) = post_sync(&state, body).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{again}");
            assert_eq!(again, json!({"error":"path busy","code":"path_busy"}));
            assert_eq!(text(&state), "one note\n");
        }

        /// A push held from the read until past the answer's limit is answered
        /// 503, no earlier than the limit; the exchange still runs to its end
        /// once let go, and its attachment is gone after it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_push_held_past_the_answer_limit_is_answered_503_and_its_exchange_still_ends() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let session = state.workspace.docs.get("a.md").unwrap();
            let (read, release) = test_wait_before_next_push_task(root.path());
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let sent = Instant::now();
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { post_sync(&state, body).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .expect("the push is read within the window")
                .expect("the hold says so");
            let (status, answer) =
                tokio::time::timeout(PUSH_ANSWER_LIMIT + ATTACH_WINDOW, answering)
                    .await
                    .expect("the sync answers")
                    .unwrap();
            let waited = sent.elapsed();
            let held = session.attach_count();
            release.send(()).unwrap();
            let ended = attachments_reach(&session, 0).await;
            assert_eq!(
                (status, waited >= PUSH_ANSWER_LIMIT, held, ended),
                (StatusCode::SERVICE_UNAVAILABLE, true, 1, true),
                "(the answer, not before the limit, the attachment while the push is held, \
                 gone once it is let go): {answer} after {waited:?}"
            );
            assert_eq!(text(&state), "one note\n");
        }

        /// A newer attach of the same client while the sync's push waits ends
        /// the sync's attachment: its answer's last frame is `superseded`, no
        /// flush follows, and the push is not taken.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_newer_attach_of_the_client_while_the_push_waits_ends_the_answer_superseded() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let (read, release) = test_wait_before_next_push_task(root.path());
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .expect("the push is read within the window")
                .expect("the hold says so");
            let newer = state
                .workspace
                .docs
                .attach_wire(&workspace, "a.md", "win-2", None, Some("c1"), None, false)
                .await
                .unwrap();
            release.send(()).unwrap();
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "error"],
                "{answer}"
            );
            assert_eq!(heard[4]["reason"], "superseded", "{answer}");
            assert!(!newer.terminated(), "the newer attachment stands");
            assert_eq!(text(&state), "one note\n");
            assert_eq!(
                state.workspace.docs.get("a.md").unwrap().attach_count(),
                1,
                "the newer attachment's alone"
            );
        }

        /// A socket of the same client that dials while the sync's forced
        /// flush waits on the file meets no attachment of the sync: the sync
        /// ended it before the flush. The flush holds the path, so the
        /// socket's attach waits for its admission until the flush ends, and
        /// then attaches. Neither is superseded: the sync's answer ends with
        /// the flush, and the socket hears no error.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_socket_of_the_client_attached_while_the_forced_flush_waits_supersedes_nothing() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let peer = state
                .workspace
                .docs
                .attach(&workspace, "a.md", "peer", None)
                .await
                .unwrap();
            peer.push(
                Ok(&workspace),
                0,
                Some(&epoch),
                vec![UpdateJson {
                    client_id: "p".to_string(),
                    changes: serde_json::from_value(json!([9, [0, "y"]])).unwrap(),
                }],
            )
            .await
            .expect("fixture: the peer's push commits");
            let session = state.workspace.docs.get("a.md").unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, release_rx) = tokio::sync::oneshot::channel();
            session.test_hold_next_write(crate::path_gate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: release_rx,
            });
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move {
                    sync_within(
                        &state,
                        json!({"path": "a.md", "w": "win-1", "client": "c1", "flush": true}),
                        HELD,
                    )
                    .await
                }
            });
            tokio::time::timeout(ATTACH_WINDOW, entered)
                .await
                .expect("the forced flush reaches its write")
                .expect("the gate says so");
            let (address, server) = serve(Arc::clone(&state)).await;
            let dialing = tokio::spawn(open_note_with(address, "client=c1"));
            tokio::time::timeout(ATTACH_WINDOW, async {
                while state.workspace.gate.test_users("a.md") < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the socket's attach waits for the flush's path");
            let _ = release.send(());
            let (mut socket, opening) = tokio::time::timeout(ATTACH_WINDOW, dialing)
                .await
                .expect("the socket attaches once the flush ends")
                .unwrap();
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            let heard = frames(&answer);
            let socket_heard = frames_until_quiet(&mut socket).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(kinds(&heard), ["hello", "snapshot", "flush"], "{answer}");
            assert_eq!(heard[2]["dirty"], false, "{answer}");
            assert_eq!(opening["type"], "snapshot", "{opening}");
            assert!(
                socket_heard.iter().all(|frame| frame["type"] != "error"),
                "the socket was ended: {socket_heard:?}"
            );
            assert_eq!(session.attach_count(), 2, "the peer and the socket");
            assert_eq!(
                std::fs::read_to_string(root.path().join("a.md")).unwrap(),
                "one note\ny"
            );
            drop(peer);
            server.abort();
        }

        /// A lost base on a session whose file is gone is no rotation a later
        /// attach can take: the sync answers as the socket does, 200 with the
        /// hello and `attach-failed` in the socket's words, and the session
        /// stays removed in the history it had.
        #[tokio::test]
        async fn a_lost_base_on_a_removed_session_is_answered_attach_failed() {
            let (_cfg, root, state) = note_state();
            opened(&state).await;
            let session = remove_the_note(&state, root.path()).await;
            let epoch = session.epoch();
            let lost = with(at(&epoch, 5, "one note\n"), "flush", json!(true));
            let (status, answer) = post_sync(&state, lost).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(
                frames(&answer),
                vec![
                    hello(),
                    json!({
                        "type": "error", "reason": "attach-failed",
                        "message": "io error: not found: a.md",
                    }),
                ],
            );
            assert!(session.is_removed(), "the session stays removed");
            assert_eq!(session.epoch(), epoch, "the history did not rotate");
            assert_eq!(session.attach_count(), 0);
        }

        /// A close of the registry while the sync's push is held ends the
        /// exchange: the session's `closed` is the answer's last frame, and
        /// no flush follows it with `flush: true`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_close_while_the_push_is_held_ends_the_answer_closed_with_no_flush() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let (read, release) = test_wait_before_next_push_task(root.path());
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .expect("the push is read within the window")
                .expect("the hold says so");
            let _closed = state
                .workspace
                .docs
                .close_all("reset", Some(&workspace), &state.self_writes)
                .await;
            let _ = release.send(());
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "closed"],
                "{answer}"
            );
            assert_eq!(heard[4], json!({"type": "closed", "reason": "reset"}));
        }

        /// The tenant's shutdown close of its documents as a shutdown runs
        /// it: every record written first, then the close of `stop`.
        async fn shut_down(
            state: &AppState,
            workspace: &Arc<Workspace>,
            stop: chan_library::StopKind,
        ) {
            state.workspace.docs.record_all(workspace).await;
            let _closed = state
                .workspace
                .docs
                .close_all_at_shutdown(Some(workspace), &state.self_writes, stop)
                .await;
        }

        /// A close at the process's exit while the sync's push is held tells
        /// the attachment nothing, neither `closed` nor an `error`, so the
        /// list would stop short of the push's answer and the forced flush
        /// with nothing saying why: the answer is 503 in words of its own.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_exit_while_the_push_is_held_is_answered_503() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let (read, release) = test_wait_before_next_push_task(root.path());
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .expect("the push is read within the window")
                .expect("the hold says so");
            shut_down(&state, &workspace, chan_library::StopKind::Exit).await;
            let _ = release.send(());
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            assert_eq!(
                (status, answer),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": SYNC_CLOSED_AT_EXIT})
                )
            );
        }

        /// A sync with `flush: true` and no push, on a session holding a
        /// failed write's error, which its attach restates after the snapshot,
        /// held right after the attach while the tenant shuts down with
        /// `stop`: the status and the answer's body. The error is a real
        /// failed flush's, whose file became a folder once its preflight
        /// passed.
        async fn closed_after_a_restated_flush_error(
            stop: chan_library::StopKind,
        ) -> (StatusCode, Value) {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let peer = state
                .workspace
                .docs
                .attach(&workspace, "a.md", "peer", None)
                .await
                .unwrap();
            peer.push(
                Ok(&workspace),
                0,
                Some(&epoch),
                vec![UpdateJson {
                    client_id: "p".to_string(),
                    changes: serde_json::from_value(json!([9, [0, "y"]])).unwrap(),
                }],
            )
            .await
            .expect("fixture: the peer's push commits");
            let session = state.workspace.docs.get("a.md").unwrap();
            session.test_fail_after_preflight();
            assert!(
                !flush_session(&session, &workspace, &state.self_writes).await,
                "fixture: the flush fails"
            );
            assert!(
                session.test_flush_failures().1.is_some(),
                "fixture: the session holds the failed write's error"
            );
            let (attached, release) = test_wait_after_next_sync_attach(root.path());
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move {
                    sync_within(
                        &state,
                        json!({"path": "a.md", "w": "win-1", "client": "c1", "flush": true}),
                        HELD,
                    )
                    .await
                }
            });
            tokio::time::timeout(ATTACH_WINDOW, attached)
                .await
                .expect("the sync attaches within the window")
                .expect("the hold says so");
            shut_down(&state, &workspace, stop).await;
            let _ = release.send(());
            let answered = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            drop(peer);
            answered
        }

        /// A close at the process's exit that takes the session once the
        /// sync attached, its attach having restated a standing flush error:
        /// the list would end with that error, a whole answer's form for a
        /// forced flush that failed, though no forced flush ran. The answer
        /// is 503 in words of its own.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_exit_after_an_attach_restating_a_flush_error_is_answered_503() {
            let (status, answer) =
                closed_after_a_restated_flush_error(chan_library::StopKind::Exit).await;
            assert_eq!(
                (status, answer),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error": SYNC_CLOSED_AT_EXIT})
                )
            );
        }

        /// The same close for good tells the attachment `closed`, which ends
        /// the list: 200, after the restated error, with no forced flush.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_close_for_good_after_an_attach_restating_a_flush_error_ends_the_answer_closed() {
            let (status, answer) =
                closed_after_a_restated_flush_error(chan_library::StopKind::Close).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                (
                    &heard[1]["type"],
                    heard[2]["type"] == "flush" && heard[2]["error"].is_string()
                ),
                (&json!("snapshot"), true),
                "the attach's snapshot and its restated error: {answer}"
            );
            assert_eq!(
                heard.last(),
                Some(&json!({"type": "closed", "reason": "shutdown"})),
                "{answer}"
            );
        }

        /// A close of the registry that lands once the exchange's attachment
        /// ended and before its forced flush, the session's text unwritten
        /// and recorded: the forced flush asks nothing of the closed session,
        /// so nothing is counted as a failed write and no file is written
        /// after the close, and the answer ends with the flush state the close
        /// left, which says the session is dirty.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_close_before_the_forced_flush_writes_nothing_and_answers_the_flush_state() {
            let (_cfg, root, state) = note_state();
            let (epoch, token) = opened(&state).await;
            state.workspace.docs.test_set_push_deadline(HELD);
            let session = state.workspace.docs.get("a.md").unwrap();
            let (reached, release) = test_wait_before_next_forced_flush(root.path());
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, reached)
                .await
                .expect("the exchange reaches its forced flush within the window")
                .expect("the hold says so");
            // With no workspace the close writes nothing: the pushed text
            // stays unwritten, kept in its record.
            let closed = state
                .workspace
                .docs
                .close_all("reset", None, &state.self_writes)
                .await;
            let file = root.path().join("a.md");
            let on_disk = || {
                (
                    std::fs::read(&file).unwrap(),
                    std::fs::metadata(&file).unwrap().modified().unwrap(),
                )
            };
            let at_the_close = on_disk();
            let failures_at_the_close = session.test_flush_failures();
            let _ = release.send(());
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "updates", "push-ok", "flush"],
                "{answer}"
            );
            assert_eq!(
                (
                    closed.unwritten,
                    session.http_read_view().content,
                    &heard[6],
                    session.test_flush_failures()
                ),
                (
                    vec!["a.md".to_string()],
                    "one note\nx".to_string(),
                    &json!({"type": "flush", "dirty": true, "mtime_ns": token, "size": 9}),
                    failures_at_the_close
                ),
                "(what the close left unwritten, the session's text, the answer's last frame, \
                 the failed writes counted)"
            );
            assert_eq!(
                on_disk(),
                at_the_close,
                "a file was written after the close"
            );
        }

        /// An exchange held between the end of its attachment and its forced
        /// flush while the gate begins a new generation: the flush is admitted
        /// in the generation the exchange was minted and attached in, which
        /// the gate has left, so it is refused at once and writes nothing. The
        /// push, accepted before, is in the session; the answer is 200 and
        /// ends with the flush error frame in the gate's words, the file is as
        /// it was, and the session holds text its file lacks.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_forced_flush_for_a_generation_the_gate_left_answers_a_flush_error_and_writes_nothing(
        ) {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            state.workspace.docs.test_set_push_deadline(HELD);
            let session = state.workspace.docs.get("a.md").unwrap();
            let file = root.path().join("a.md");
            let before = std::fs::read(&file).unwrap();
            let (reached, release) = test_wait_before_next_forced_flush(root.path());
            let body = with(
                with(
                    at(&epoch, 0, "one note\n"),
                    "push",
                    push(&epoch, 0, 1, json!([9, [0, "x"]])),
                ),
                "flush",
                json!(true),
            );
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, reached)
                .await
                .expect("the exchange reaches its forced flush within the window")
                .expect("the hold says so");
            state.workspace.gate.test_advance_generation();
            let _ = release.send(());
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            assert_eq!(status, StatusCode::OK, "{answer}");
            let heard = frames(&answer);
            assert_eq!(
                kinds(&heard),
                ["hello", "updates", "conflict", "flush", "updates", "push-ok", "flush"],
                "{answer}"
            );
            assert_eq!(
                (
                    &heard[6],
                    session.http_read_view().content,
                    std::fs::read(&file).unwrap() == before
                ),
                (
                    &json!({"type": "flush", "dirty": true, "error": "path busy"}),
                    "one note\nx".to_string(),
                    true
                ),
                "(the answer's last frame, the session's text, the file as it was)"
            );
        }

        /// A request dropped while its push is held cancels nothing: once let
        /// go, the push lands, the attachment ends, and a named attach of the
        /// same client at the base before the push hears its own numbered
        /// entry. The record's deadline is long, so the landing does not hang
        /// on the clock.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_dropped_request_cancels_nothing_its_exchange_began() {
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            state.workspace.docs.test_set_push_deadline(HELD);
            let session = state.workspace.docs.get("a.md").unwrap();
            let workspace = state.workspace.test_workspace().unwrap();
            let (read, release) = test_wait_before_next_push_task(root.path());
            let edit = push(&epoch, 0, 1, json!([9, [0, "x"]]));
            let body = with(at(&epoch, 0, "one note\n"), "push", edit.clone());
            let request = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .expect("the push is read within the window")
                .expect("the hold says so");
            request.abort();
            assert!(
                request.await.is_err_and(|e| e.is_cancelled()),
                "fixture: the request is dropped"
            );
            let _ = release.send(());
            let ended = attachments_reach(&session, 0).await;
            let base = sha("one note\n");
            let mut newer = state
                .workspace
                .docs
                .attach_wire(
                    &workspace,
                    "a.md",
                    "win-2",
                    Some(Resume {
                        version: 0,
                        epoch: Some(&epoch),
                    }),
                    Some("c1"),
                    Some(&base),
                    false,
                )
                .await
                .unwrap();
            let first = match newer.take_items().try_recv() {
                Ok(OutItem::Frame(frame)) => serde_json::from_str::<Value>(&frame).unwrap(),
                _ => Value::Null,
            };
            assert_eq!(
                (ended, text(&state), first),
                (
                    true,
                    "one note\nx".to_string(),
                    json!({"type": "updates", "version": 0, "epoch": epoch, "updates": edit["updates"]})
                ),
                "(the attachment ended, the text, the newer attach's answer)"
            );
        }

        /// A deadline that passes while the forced flush waits on the file:
        /// the answer is 503 at the exchange's limit; let go, the flush still
        /// completes, the file holds the text, and no attachment of the sync
        /// is left.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_deadline_passed_during_the_forced_flush_is_503_and_the_flush_completes() {
            const LIMIT: Duration = Duration::from_millis(300);
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            let workspace = state.workspace.test_workspace().unwrap();
            let mut peer = state
                .workspace
                .docs
                .attach(&workspace, "a.md", "peer", None)
                .await
                .unwrap();
            let mut peer_frames = peer.take_frames();
            peer.push(
                Ok(&workspace),
                0,
                Some(&epoch),
                vec![UpdateJson {
                    client_id: "p".to_string(),
                    changes: serde_json::from_value(json!([9, [0, "y"]])).unwrap(),
                }],
            )
            .await
            .expect("fixture: the peer's push commits");
            while peer_frames.try_recv().is_ok() {}
            let session = state.workspace.docs.get("a.md").unwrap();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, release_rx) = tokio::sync::oneshot::channel();
            session.test_hold_next_write(crate::path_gate::doc_sessions::RecordGate {
                entered: entered_tx,
                release: release_rx,
            });
            let sent = Instant::now();
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move {
                    sync_within(
                        &state,
                        json!({"path": "a.md", "w": "win-1", "client": "c1", "flush": true}),
                        LIMIT,
                    )
                    .await
                }
            });
            tokio::time::timeout(ATTACH_WINDOW, entered)
                .await
                .expect("the forced flush reaches its write")
                .expect("the gate says so");
            let (status, answer) = tokio::time::timeout(LIMIT + ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            let waited = sent.elapsed();
            let _ = release.send(());
            // Nothing but the exchange's own forced flush writes here: once let
            // go, it commits and tells the peer the session is clean.
            let committed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(raw) = peer_frames.recv().await {
                    let frame: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                    if frame["type"] == "flush" {
                        return frame;
                    }
                }
                Value::Null
            })
            .await
            .unwrap_or(Value::Null);
            assert_eq!(
                (&committed["dirty"], committed["error"].is_null()),
                (&json!(false), true),
                "the forced flush completes: {committed}"
            );
            assert_eq!(
                (status, &answer, waited >= LIMIT),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    &json!({"error": SYNC_UNANSWERED}),
                    true
                ),
                "after {waited:?}"
            );
            assert_eq!(
                std::fs::read_to_string(root.path().join("a.md")).unwrap(),
                "one note\ny"
            );
            assert_eq!(session.attach_count(), 1, "the peer's alone");
            drop(peer);
        }

        /// A socket's push that waits is superseded by a sync of the same
        /// client sending the same numbered push: the socket hears
        /// `superseded` once and its close, the sync's answer ends `push-ok`,
        /// the text holds the edit once, and no attachment of either is left.
        /// The socket's answer limit and the record deadline cannot run out
        /// while the sync runs.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_sync_superseding_a_socket_whose_same_push_waits_lands_the_edit_once() {
            use super::answer_bound::{next_with_reason, Route};
            let (_cfg, root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            state.workspace.docs.test_set_push_deadline(HELD);
            let session = state.workspace.docs.get("a.md").unwrap();
            let query = DocQuery {
                h: None,
                path: "a.md".to_string(),
                w: "win-1".to_string(),
                client: Some("c1".to_string()),
                base_sha256: Some(sha("one note\n")),
                snapshot: None,
                version: Some(0),
                epoch: Some(epoch.clone()),
                root: None,
                draft_id: None,
            };
            let mut socket = Route::dial(&state, query, HELD);
            let opening = (
                socket.next().await,
                socket.next().await,
                socket.next().await,
            );
            let edit = push(&epoch, 0, 1, json!([9, [0, "x"]]));
            let (read, release) = test_wait_before_next_push_task(root.path());
            socket.send(edit.to_string());
            tokio::time::timeout(ATTACH_WINDOW, read)
                .await
                .expect("the socket reads its push")
                .expect("the hold says so");
            let (status, answer) =
                post_sync(&state, with(at(&epoch, 0, "one note\n"), "push", edit)).await;
            let _ = release.send(());
            let heard = (
                socket.next().await,
                next_with_reason(&mut socket).await,
                socket.next().await,
                socket.next().await,
            );
            let ended = attachments_reach(&session, 0).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(
                kinds(&frames(&answer)),
                ["hello", "updates", "conflict", "flush", "updates", "push-ok"],
                "{answer}"
            );
            assert_eq!(
                (opening, heard, text(&state), ended),
                (
                    (
                        "updates".to_string(),
                        "conflict".to_string(),
                        "flush".to_string()
                    ),
                    (
                        "read".to_string(),
                        "error superseded".to_string(),
                        "close 1008".to_string(),
                        "none".to_string()
                    ),
                    "one note\nx".to_string(),
                    true
                ),
                "(the socket's opening, what its transport saw from its push on, the text, \
                 no attachment left)"
            );
        }

        /// A newer attach of the same client while the sync's push is being
        /// recorded waits for the record, so the edit lands once and the
        /// newer attachment hears it as landed; the sync's answer holds
        /// `push-ok`, with at most `superseded` after it, and the newer
        /// attachment is the one left counted.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_newer_attach_while_the_push_is_recorded_hears_it_landed_once() {
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = opened(&state).await;
            state.workspace.docs.test_set_push_deadline(HELD);
            let workspace = state.workspace.test_workspace().unwrap();
            let session = state.workspace.docs.get("a.md").unwrap();
            let hold = super::answer_bound::StepHold::new(&state);
            let body = with(
                at(&epoch, 0, "one note\n"),
                "push",
                push(&epoch, 0, 1, json!([9, [0, "x"]])),
            );
            let answering = tokio::spawn({
                let state = Arc::clone(&state);
                async move { sync_within(&state, body, HELD).await }
            });
            assert!(hold.entered(), "fixture: the push's record is held");
            let newer = tokio::spawn({
                let state = Arc::clone(&state);
                let workspace = Arc::clone(&workspace);
                async move {
                    state
                        .workspace
                        .docs
                        .attach_wire(&workspace, "a.md", "win-2", None, Some("c1"), None, false)
                        .await
                }
            });
            assert!(
                path_lock_users_reach(&state, "a.md", 1).await,
                "fixture: the newer attach is under way"
            );
            hold.release();
            let (status, answer) = tokio::time::timeout(ATTACH_WINDOW, answering)
                .await
                .expect("the sync answers")
                .unwrap();
            let mut newer = tokio::time::timeout(ATTACH_WINDOW, newer)
                .await
                .expect("the newer attach answers")
                .unwrap()
                .unwrap();
            let first = match newer.take_items().try_recv() {
                Ok(OutItem::Frame(frame)) => serde_json::from_str::<Value>(&frame).unwrap(),
                _ => Value::Null,
            };
            let heard = frames(&answer);
            let ok = heard.iter().position(|frame| frame["type"] == "push-ok");
            let after: Vec<Value> = ok.map_or_else(Vec::new, |ok| heard[ok + 1..].to_vec());
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert!(ok.is_some(), "{answer}");
            assert!(
                after.len() <= 1
                    && after
                        .iter()
                        .all(|frame| frame["type"] == "error" && frame["reason"] == "superseded"),
                "{answer}"
            );
            assert_eq!(
                (&first["type"], &first["landed"], text(&state)),
                (&json!("snapshot"), &json!(1), "one note\nx".to_string()),
                "{first}"
            );
            assert_eq!(session.attach_count(), 1, "the newer attachment's alone");
        }

        /// The answer is the frames as the serializer wrote them, embedded
        /// byte for byte, not parsed and written again in another key order.
        #[tokio::test]
        async fn the_answers_frames_are_embedded_as_the_serializer_wrote_them() {
            use tower::ServiceExt;
            let (_cfg, _root, state) = note_state();
            let response = crate::router(Arc::clone(&state))
                .oneshot(
                    axum::http::Request::post("/api/doc/sync")
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(
                            json!({"path": "a.md", "w": "win-1", "client": "c1"}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let content_type = response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8(bytes.to_vec()).unwrap();
            assert_eq!(
                (status, content_type.as_deref()),
                (StatusCode::OK, Some("application/json"))
            );
            assert!(
                body.starts_with(
                    r#"{"frames":[{"type":"hello","caps":["durable-ack","lineage"]},{"type":"snapshot","path":"a.md","#
                ),
                "{body}"
            );
        }
    }

    /// The document socket's row and the sync's row, each a row of one typed
    /// operation, through the tenant's own router over a real workspace:
    /// what a dial and an exchange admit at the gate, what a request its
    /// extractor or its body's check rejects leaves behind, and what an
    /// admit another tenant minted is answered. No flusher, reconciler or
    /// reaper runs on these tenants, so a tenant's admission log holds what
    /// its requests admitted and nothing else.
    pub(in crate::path_gate::session) mod typed_ops {
        use super::*;
        use serde_json::json;
        use tower::ServiceExt;

        use crate::path_gate::doc_sessions::DocSession;
        use crate::path_gate::endpoint::{GetDocWs, PostDocSync};
        use crate::path_gate::http::test_support::{issued, minted_admit};
        use crate::path_gate::http::{Assembly, MintWitness, RowKey};
        use crate::path_gate::op::Source;
        use crate::path_gate::witness::{AdmissionRecord, Entry, Origin, PassId, Spawner};
        use crate::path_gate::{top_level, Op};
        use crate::route_authority::{OpId, TenantTable, Verb};

        /// What the upgrade answers a request whose `Connection` header asks
        /// for none, in its own words.
        const NO_UPGRADE: &str = "Connection header did not include 'upgrade'";

        /// What the query's extractor answers a query its row's type cannot
        /// be read from, in the refusal envelope's words.
        const BAD_QUERY: &str = "the query string does not match what this route accepts";

        /// The tenant's admission log.
        fn admissions(state: &AppState) -> Vec<AdmissionRecord> {
            state.workspace.gate.test_witness().admissions()
        }

        /// One admission the gate granted: `op` over the key `path`, in
        /// `generation`.
        fn admission(op: Op, path: &str, generation: u64) -> AdmissionRecord {
            AdmissionRecord {
                op,
                keys: vec![path.to_owned()],
                generation,
            }
        }

        /// The whole body of `response`.
        async fn body_of(response: Response) -> Vec<u8> {
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body")
                .to_vec()
        }

        /// The whole body of `response`, which is JSON.
        async fn body_json(response: Response) -> Value {
            serde_json::from_slice(&body_of(response).await).expect("a JSON answer")
        }

        /// What an operation answers an admit that is not its tenant's own,
        /// as a status and a body.
        fn assert_identity_refused(status: StatusCode, body: &[u8]) {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                serde_json::from_slice::<Value>(body).expect("a JSON answer"),
                json!({"error": "operation identity mismatch"})
            );
        }

        /// The types of the frames of a sync's answer, in order.
        fn kinds(answer: &Value) -> Vec<&str> {
            answer["frames"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|frame| frame["type"].as_str().unwrap_or_default())
                .collect()
        }

        /// Whether `session` comes to hold no attachment within ten seconds:
        /// a socket's detach tells nobody.
        async fn detached(session: &DocSession) -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while session.attach_count() != 0 {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            true
        }

        /// Serve `app` on a loopback port.
        async fn serve_app(
            app: axum::Router,
        ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            (address, server)
        }

        /// Post `body` as JSON to `/api/doc/sync` through the tenant's whole
        /// router: the answer as the router gave it, with what the row's
        /// mint left on it.
        async fn sync_response(state: &Arc<AppState>, body: Value) -> Response {
            crate::router(Arc::clone(state))
                .oneshot(
                    axum::http::Request::post("/api/doc/sync")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(body.to_string()))
                        .expect("request"),
                )
                .await
                .expect("infallible router")
        }

        /// The attachment a dial or a sync creates on a fresh tenant. Both
        /// kinds of socket keep the dial's identity past the upgrade.
        pub struct ExpectedAttachment {
            origin: Origin,
            generation: u64,
            path: &'static str,
            attach_id: u64,
        }

        impl ExpectedAttachment {
            /// There is no response extension on the client side of the
            /// upgrade. Only the nonce comes from the admission.
            pub fn dial(
                state: &AppState,
                path: &'static str,
                route: &'static str,
                op: OpId,
            ) -> Self {
                let gate = &state.workspace.gate;
                let entries = gate.test_witness().timeline();
                let [Entry::Admission {
                    origin: Some(Origin::Request { source, .. }),
                    ..
                }] = entries.as_slice()
                else {
                    panic!("expected one admission for the dial, got {entries:?}");
                };
                let dial = Self {
                    origin: Origin::Request {
                        source: Source::Http {
                            table: TenantTable::Workspace,
                            row: RowKey {
                                verb: Verb::Get,
                                path: route,
                            },
                            branch: None,
                            nonce: source.nonce(),
                        },
                        op,
                    },
                    generation: gate.test_generation(),
                    path,
                    attach_id: 1,
                };
                assert_eq!(entries, [dial.admit(Op::Attach)]);
                dial
            }

            pub fn admit(&self, op: Op) -> Entry {
                Entry::Admission {
                    origin: Some(self.origin),
                    record: admission(op, self.path, self.generation),
                }
            }

            pub fn push(&self, version: u64) -> Entry {
                Entry::Push {
                    origin: Some(self.origin),
                    generation: self.generation,
                    attach_id: self.attach_id,
                    path: self.path.into(),
                    version,
                }
            }

            pub fn detach(&self, dirty: bool) -> Entry {
                Entry::Detach {
                    origin: Some(self.origin),
                    generation: self.generation,
                    attach_id: self.attach_id,
                    path: self.path.into(),
                    dirty,
                    asked: true,
                }
            }

            /// A pass can admit a clean session to consume a prompt flush.
            /// Only a pass that published a version leaves a settlement.
            pub fn assert_pass(
                &self,
                entries: &[Entry],
                spawner: Spawner,
                flush_now: bool,
                written: Option<u64>,
            ) -> PassId {
                let Some(&Entry::Sample { pass, .. }) = entries.first() else {
                    panic!("expected a flusher sample, got {entries:?}");
                };
                let mut expected = vec![
                    Entry::Sample {
                        pass,
                        path: self.path.into(),
                        flush_now,
                        due: true,
                    },
                    Entry::Admission {
                        origin: Some(Origin::Background { spawner, pass }),
                        record: admission(Op::Flush, self.path, self.generation),
                    },
                ];
                if let Some(version) = written {
                    expected.push(Entry::Settled {
                        pass,
                        path: self.path.into(),
                        version,
                        generation: self.generation,
                    });
                }
                assert_eq!(entries, expected);
                pass
            }
        }

        fn append(version: u64) -> Value {
            json!({
                "type": "push", "version": version,
                "updates": [{"clientID": "c1", "changes": [9 + version, [0, "x"]]}]
            })
        }

        async fn push_note(client: &mut Client, version: u64) {
            send_text(client, append(version).to_string()).await;
            let (_, answer, close) = answer_to_push(client).await;
            assert_eq!(answer["type"], "push-ok", "{answer}");
            assert_eq!(answer["version"], version + 1);
            assert_eq!(close, None);
        }

        #[tokio::test]
        async fn a_document_socket_records_each_accepted_push_and_its_detach_under_its_dial() {
            let (_cfg, _root, state) = note_state();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let (mut client, _) = attach_note(address).await;
            let dial = ExpectedAttachment::dial(&state, "a.md", "/api/doc/ws", OpId::DocSocket);
            let session = state.workspace.docs.get("a.md").expect("note");
            push_note(&mut client, 0).await;
            push_note(&mut client, 1).await;
            state.workspace.gate.test_advance_generation();
            assert_push_refused(&mut client, &append(2), "resetting").await;
            assert!(detached(&session).await);
            assert_eq!(session.authority_view().0, "one note\nxx");
            assert_eq!(session.http_read_view().authority_version, 2);
            assert_eq!(
                state.workspace.gate.test_witness().timeline(),
                [
                    dial.admit(Op::Attach),
                    dial.push(1),
                    dial.push(2),
                    dial.detach(true)
                ]
            );
            server.abort();
        }

        #[tokio::test]
        async fn a_sync_exchange_records_its_push_and_its_detach_under_its_requests_nonce() {
            let (_cfg, _root, state) = note_state();
            let (epoch, _) = sync::opened(&state).await;
            let mut body = sync::at(&epoch, 0, "one note\n");
            body["push"] = sync::push(&epoch, 0, 1, json!([9, [0, "x"]]));
            body["flush"] = json!(true);
            let gate = &state.workspace.gate;
            let generation = gate.test_generation();
            let start = gate.test_witness().timeline().len();
            let response = sync_response(&state, body).await;
            assert_eq!(response.status(), StatusCode::OK);
            let sync = ExpectedAttachment {
                origin: Origin::Request {
                    source: Source::Http {
                        table: TenantTable::Workspace,
                        row: RowKey {
                            verb: Verb::Post,
                            path: "/api/doc/sync",
                        },
                        branch: None,
                        nonce: issued(&response).nonce,
                    },
                    op: OpId::DocSync,
                },
                generation,
                path: "a.md",
                attach_id: 2,
            };
            let answer = body_json(response).await;
            assert_eq!(
                kinds(&answer),
                ["hello", "updates", "conflict", "flush", "updates", "push-ok", "flush"]
            );
            assert_eq!(answer["frames"][6]["dirty"], false);
            assert_eq!(
                &gate.test_witness().timeline()[start..],
                [
                    sync.admit(Op::Attach),
                    sync.push(1),
                    sync.detach(true),
                    sync.admit(Op::Flush),
                ]
            );
        }

        #[tokio::test]
        async fn a_dirty_document_detach_is_settled_by_one_flusher_pass() {
            let (_cfg, _root, state) = note_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let (mut client, _) = attach_note(address).await;
            let dial = ExpectedAttachment::dial(&state, "a.md", "/api/doc/ws", OpId::DocSocket);
            let session = state.workspace.docs.get("a.md").expect("note");
            push_note(&mut client, 0).await;
            assert_eq!(session.test_flush_state(), (true, false));
            assert_eq!(workspace.read_text("a.md").unwrap(), "one note\n");
            client.close(None).await.expect("close the socket");
            assert!(detached(&session).await);
            state
                .workspace
                .docs
                .flush_pass(&workspace, &state.self_writes)
                .await;
            let entries = state.workspace.gate.test_witness().timeline();
            assert_eq!(
                entries[..3],
                [dial.admit(Op::Attach), dial.push(1), dial.detach(true)]
            );
            dial.assert_pass(&entries[3..], Spawner::DocFlusher, true, Some(1));
            assert_eq!(workspace.read_text("a.md").unwrap(), "one note\nx");
            assert_eq!(session.test_flush_state(), (false, false));
            server.abort();
        }

        #[tokio::test]
        async fn a_pass_that_sampled_before_the_detach_settles_with_its_sample_unset() {
            let (_cfg, _root, state) = note_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let (mut client, _) = attach_note(address).await;
            let dial = ExpectedAttachment::dial(&state, "a.md", "/api/doc/ws", OpId::DocSocket);
            let session = state.workspace.docs.get("a.md").expect("note");
            push_note(&mut client, 0).await;
            assert_eq!(session.test_flush_state(), (true, false));
            session.test_backdate_dirty();
            state
                .workspace
                .docs
                .flush_pass(&workspace, &state.self_writes)
                .await;
            assert_eq!(workspace.read_text("a.md").unwrap(), "one note\nx");
            assert_eq!(session.test_flush_state(), (false, false));
            client.close(None).await.expect("close the socket");
            assert!(detached(&session).await);
            state
                .workspace
                .docs
                .flush_pass(&workspace, &state.self_writes)
                .await;
            let entries = state.workspace.gate.test_witness().timeline();
            assert_eq!(entries[..2], [dial.admit(Op::Attach), dial.push(1)]);
            let before = dial.assert_pass(&entries[2..5], Spawner::DocFlusher, false, Some(1));
            assert_eq!(entries[5], dial.detach(false));
            let after = dial.assert_pass(&entries[6..], Spawner::DocFlusher, true, None);
            assert_ne!(before, after);
            server.abort();
        }

        /// A dial of the note through the tenant's own router, served on a
        /// loopback port, hears its hello and its snapshot and admits once:
        /// an attach over the note's own key, in the generation the gate was
        /// in. Closing the socket ends its attachment and admits nothing.
        #[tokio::test]
        async fn a_document_socket_dialled_through_the_tenants_router_attaches_once() {
            let (_cfg, _root, state) = note_state();
            let generation = state.workspace.gate.test_generation();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let (mut client, snapshot) = attach_note(address).await;
            assert_eq!(snapshot["doc"], "one note\n", "{snapshot}");
            let session = state
                .workspace
                .docs
                .get("a.md")
                .expect("the dial loads the note");
            assert_eq!(session.attach_count(), 1, "the socket holds its attachment");
            let attached = [admission(Op::Attach, "a.md", generation)];
            assert_eq!(admissions(&state), attached);
            client.close(None).await.expect("close the socket");
            assert!(
                detached(&session).await,
                "the socket's close ends its attachment"
            );
            assert_eq!(admissions(&state), attached, "a detach admits nothing");
            server.abort();
        }

        /// One exchange through the tenant's own router that asks for a
        /// flush runs on its row's one ticket and admits twice, each over
        /// the note's own key in the generation the request was minted in:
        /// the attach, whose admission went with its answer, then the forced
        /// flush. The exchange's attachment is gone by its answer.
        #[tokio::test]
        async fn a_sync_exchange_through_the_tenants_router_attaches_and_flushes_under_one_ticket()
        {
            let (_cfg, _root, state) = note_state();
            let generation = state.workspace.gate.test_generation();
            let body = json!({"path": "a.md", "w": "win-1", "client": "c1", "flush": true});
            let response = sync_response(&state, body).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(issued(&response).ticket, "the row holds a ticket");
            let answer = body_json(response).await;
            assert_eq!(kinds(&answer), ["hello", "snapshot", "flush"], "{answer}");
            assert_eq!(
                admissions(&state),
                [
                    admission(Op::Attach, "a.md", generation),
                    admission(Op::Flush, "a.md", generation),
                ]
            );
            let session = state
                .workspace
                .docs
                .get("a.md")
                .expect("the sync loads the note");
            assert_eq!(
                session.attach_count(),
                0,
                "the exchange's attachment ended with it"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_dial_whose_client_leaves_before_its_upgrade_admits_nothing() {
            use tokio::io::AsyncWriteExt;

            let (_cfg, _root, state) = note_state();
            state.workspace.test_workspace().unwrap().write_text(
                "b.excalidraw",
                r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
            ).unwrap();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let idle = Arc::strong_count(&state);
            for (route, path) in [("doc", "a.md"), ("scene", "b.excalidraw")] {
                let (reached, release) = test_hold_next(&TEST_UPGRADE_WAITS, &state.workspace.root);
                let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
                client.set_zero_linger().unwrap();
                let request = format!(
                    "GET /api/{route}/ws?path={path}&w=win-1 HTTP/1.1\r\n\
                     Host: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                     Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                );
                client.write_all(request.as_bytes()).await.unwrap();
                tokio::time::timeout(ATTACH_WINDOW, reached)
                    .await
                    .expect("the dial reaches the upgrade")
                    .expect("the hold signals");
                assert!(Arc::strong_count(&state) > idle);
                drop(client);
                release.send(()).expect("the dial is held");

                // The handler hands a state reference to the upgrade callback.
                // Wait for both to let go before inspecting the registries.
                tokio::time::timeout(ATTACH_WINDOW, async {
                    while Arc::strong_count(&state) != idle {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the dial ends");
                assert_eq!(admissions(&state), [], "{route}");
                assert!(state.workspace.docs.get("a.md").is_none());
                assert!(state.workspace.scenes.get("b.excalidraw").is_none());
            }
            server.abort();
        }

        /// A GET of a socket row that asks for no upgrade passed the row's
        /// mint, which issued it a ticket, and is refused by the upgrade's
        /// extractor in the upgrade's own words: the context it was issued is
        /// dropped unused, so it admits nothing and loads no session. So it
        /// is for the document's row and the drawing's, and for each under a
        /// prefix the tenant's router is nested at.
        #[tokio::test]
        async fn a_get_with_no_upgrade_on_a_socket_row_admits_nothing() {
            let (_cfg, _root, state) = note_state();
            let routers = [
                ("", crate::router(Arc::clone(&state))),
                (
                    "/workspace",
                    axum::Router::new().nest("/workspace", crate::router(Arc::clone(&state))),
                ),
            ];
            for (prefix, router) in routers {
                for (row, query) in [
                    ("/api/doc/ws", "path=a.md&w=win-1"),
                    ("/api/scene/ws", "path=b.excalidraw&w=win-1"),
                ] {
                    let uri = format!("{prefix}{row}?{query}");
                    let response = router
                        .clone()
                        .oneshot(
                            axum::http::Request::get(uri.as_str())
                                .body(axum::body::Body::empty())
                                .expect("request"),
                        )
                        .await
                        .expect("infallible router");
                    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
                    let Some(witness) = response.extensions().get::<MintWitness>() else {
                        panic!("{uri} passed no mint");
                    };
                    assert_eq!((witness.verb, witness.path), (Verb::Get, row), "{uri}");
                    assert!(issued(&response).ticket, "{uri}: the row holds a ticket");
                    assert_eq!(
                        String::from_utf8_lossy(&body_of(response).await),
                        NO_UPGRADE,
                        "{uri}"
                    );
                }
            }
            assert_eq!(admissions(&state), [], "a rejected request admits nothing");
            assert!(state.workspace.docs.get("a.md").is_none());
            assert!(state.workspace.scenes.get("b.excalidraw").is_none());
        }

        /// A GET of a socket row whose query names a path and no window,
        /// and that asks for no upgrade, passed the row's mint, which issued
        /// it a ticket, and is refused 400 in the query's sentence and not
        /// the upgrade's: the row's handler reads its query before its
        /// upgrade. It admits nothing and loads no session. So it is for the
        /// document's row and the drawing's.
        #[tokio::test]
        async fn a_socket_row_refuses_a_bad_query_before_it_reads_the_upgrade() {
            let (_cfg, _root, state) = note_state();
            let router = crate::router(Arc::clone(&state));
            for (row, query) in [
                ("/api/doc/ws", "path=a.md"),
                ("/api/scene/ws", "path=b.excalidraw"),
            ] {
                let uri = format!("{row}?{query}");
                let response = router
                    .clone()
                    .oneshot(
                        axum::http::Request::get(uri.as_str())
                            .body(axum::body::Body::empty())
                            .expect("request"),
                    )
                    .await
                    .expect("infallible router");
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
                let Some(witness) = response.extensions().get::<MintWitness>() else {
                    panic!("{uri} passed no mint");
                };
                assert_eq!((witness.verb, witness.path), (Verb::Get, row), "{uri}");
                assert!(issued(&response).ticket, "{uri}: the row holds a ticket");
                let body = body_of(response).await;
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).ok(),
                    Some(json!({"error": BAD_QUERY})),
                    "{uri}: {}",
                    String::from_utf8_lossy(&body)
                );
            }
            assert_eq!(admissions(&state), [], "a rejected request admits nothing");
            assert!(state.workspace.docs.get("a.md").is_none());
            assert!(state.workspace.scenes.get("b.excalidraw").is_none());
        }

        /// A sync whose body no exchange can start from, here a push beside
        /// a forced snapshot, passed the row's mint and its body's extractor
        /// and is refused 400 by the operation, in the sentence of the
        /// body's check, before the registry is asked for anything: it
        /// admits nothing and loads no session.
        #[tokio::test]
        async fn a_sync_body_no_exchange_can_start_from_admits_nothing() {
            let (_cfg, _root, state) = note_state();
            let body = json!({
                "path": "a.md", "w": "win-1", "client": "c1",
                "epoch": ANOTHER_EPOCH, "version": 0, "snapshot": 1,
                "push": {
                    "type": "push", "version": 0, "epoch": ANOTHER_EPOCH, "updates": [],
                },
            });
            let response = sync_response(&state, body).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(
                issued(&response).ticket,
                "the request held its row's ticket when its body was refused"
            );
            assert_eq!(
                body_json(response).await,
                json!({"error": "a push cannot go with a forced snapshot"})
            );
            assert_eq!(admissions(&state), [], "a refused body admits nothing");
            assert!(state.workspace.docs.get("a.md").is_none());
        }

        /// The body of a first sync of client `c1` on the note that asks for
        /// a flush, as the row's handler binds it.
        fn sync_input() -> SyncBody {
            serde_json::from_value(
                json!({"path": "a.md", "w": "win-1", "client": "c1", "flush": true}),
            )
            .expect("fixture: a sync body")
        }

        /// Two tenants in one generation: a sync's admit one minted, handed
        /// to the other's operation, is refused as an invariant broken, with
        /// no session loaded and nothing admitted at either gate. The
        /// tenant's own admit, minted the same way, runs the exchange.
        #[tokio::test]
        async fn a_sync_admit_minted_by_another_tenant_is_refused() {
            let (_cfg, _root, ours) = note_state();
            let (_their_cfg, _their_root, theirs) = note_state();
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let foreign = minted_admit::<PostDocSync>(&theirs, "/api/doc/sync", sync_input()).await;
            let response = top_level(ours.workspace.op_doc_sync(&ours, foreign)).await;
            let status = response.status();
            assert_identity_refused(status, &body_of(response).await);
            assert!(ours.workspace.docs.get("a.md").is_none());
            assert!(theirs.workspace.docs.get("a.md").is_none());
            assert_eq!(admissions(&ours), []);
            assert_eq!(admissions(&theirs), []);

            let own = minted_admit::<PostDocSync>(&ours, "/api/doc/sync", sync_input()).await;
            let response = top_level(ours.workspace.op_doc_sync(&ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let answer = body_json(response).await;
            assert_eq!(kinds(&answer), ["hello", "snapshot", "flush"], "{answer}");
            assert_eq!(
                admissions(&ours),
                [
                    admission(Op::Attach, "a.md", generation),
                    admission(Op::Flush, "a.md", generation),
                ]
            );
            assert_eq!(admissions(&theirs), []);
        }

        /// Two tenants in one generation, each holding the note: a sync's
        /// admit the tenant minted itself, handed to its own operation with
        /// the other tenant's state, is refused as an invariant broken
        /// before the exchange begins: no session is loaded in either
        /// registry and nothing is admitted at either gate. The same
        /// admit's like, with the tenant's own state, runs the exchange,
        /// which attaches and flushes on that tenant alone. No route hands
        /// an operation another tenant's state; the test does.
        #[tokio::test]
        async fn a_sync_runs_on_no_other_tenants_state() {
            let (_cfg, _root, ours) = note_state();
            let (_their_cfg, _their_root, theirs) = note_state();
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let own = minted_admit::<PostDocSync>(&ours, "/api/doc/sync", sync_input()).await;
            let response = top_level(ours.workspace.op_doc_sync(&theirs, own)).await;
            let status = response.status();
            assert_identity_refused(status, &body_of(response).await);
            assert!(ours.workspace.docs.get("a.md").is_none());
            assert!(theirs.workspace.docs.get("a.md").is_none());
            assert_eq!(admissions(&ours), []);
            assert_eq!(admissions(&theirs), []);

            let own = minted_admit::<PostDocSync>(&ours, "/api/doc/sync", sync_input()).await;
            let response = top_level(ours.workspace.op_doc_sync(&ours, own)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let answer = body_json(response).await;
            assert_eq!(kinds(&answer), ["hello", "snapshot", "flush"], "{answer}");
            assert_eq!(
                admissions(&ours),
                [
                    admission(Op::Attach, "a.md", generation),
                    admission(Op::Flush, "a.md", generation),
                ]
            );
            assert!(theirs.workspace.docs.get("a.md").is_none());
            assert_eq!(admissions(&theirs), []);
        }

        /// What each operation a route of [`serve_socket_admits`] ran
        /// answered: its status and, for a refusal, its body.
        type Answers = mpsc::UnboundedReceiver<(StatusCode, Vec<u8>)>;

        /// Serve, on a loopback port, a route registered at the document
        /// socket's row through a real assembly of `minting`'s routes. Its
        /// handler binds a dial to the row's admit as the row's own handler
        /// does and hands the admit to `running`'s operation; what the
        /// operation answered, its status and the body of a refusal, is told
        /// on the channel and answered to the dial. The upgrade of the dial
        /// exists only on a served connection, so the admit is minted here
        /// and not by a request the test builds.
        async fn serve_socket_admits(
            minting: &Arc<AppState>,
            running: &Arc<AppState>,
        ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>, Answers) {
            let (answered, answers) = mpsc::unbounded_channel();
            let running = Arc::clone(running);
            let hand_over =
                move |row: Row<GetDocWs>, Query(query): Query<DocQuery>, ws: WebSocketUpgrade| {
                    let running = Arc::clone(&running);
                    let answered = answered.clone();
                    async move {
                        let response = running
                            .workspace
                            .op_doc_socket(&running, row.admit((query, ws)));
                        let status = response.status();
                        if status == StatusCode::SWITCHING_PROTOCOLS {
                            let _ = answered.send((status, Vec::new()));
                            return response;
                        }
                        let body = body_of(response).await;
                        let _ = answered.send((status, body.clone()));
                        (status, body).into_response()
                    }
                };
            let mut assembly = Assembly::new(&minting.workspace, TenantTable::Workspace);
            let app = assembly
                .get("/api/doc/ws", hand_over)
                .with_state(Arc::clone(minting));
            let (address, server) = serve_app(app).await;
            (address, server, answers)
        }

        /// Two tenants in one generation: the admit of a dial one tenant's
        /// mint issued, handed to the other's operation, is refused as an
        /// invariant broken before any upgrade: the dial's handshake fails
        /// with that answer, no session is loaded and nothing is admitted at
        /// either gate. The tenant's own admit, minted the same way,
        /// upgrades and attaches.
        #[tokio::test]
        async fn a_document_socket_admit_minted_by_another_tenant_is_refused() {
            let (_cfg, _root, ours) = note_state();
            let (_their_cfg, _their_root, theirs) = note_state();
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let (address, server, mut answers) = serve_socket_admits(&theirs, &ours).await;
            let dial = tokio_tungstenite::connect_async(format!(
                "ws://{address}/api/doc/ws?path=a.md&w=win-1"
            ))
            .await;
            match dial {
                Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                    assert_eq!(response.status().as_u16(), 500);
                }
                Ok(_) => panic!("a dial whose admit another tenant minted upgraded"),
                Err(other) => panic!("expected the handshake refused with a status, got {other:?}"),
            }
            let (status, body) = answers.recv().await.expect("the operation answered");
            assert_identity_refused(status, &body);
            assert!(ours.workspace.docs.get("a.md").is_none());
            assert!(theirs.workspace.docs.get("a.md").is_none());
            assert_eq!(admissions(&ours), []);
            assert_eq!(admissions(&theirs), []);
            server.abort();

            let (address, server, mut answers) = serve_socket_admits(&ours, &ours).await;
            let (_client, snapshot) = attach_note(address).await;
            assert_eq!(snapshot["doc"], "one note\n", "{snapshot}");
            let (status, _) = answers.recv().await.expect("the operation answered");
            assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                admissions(&ours),
                [admission(Op::Attach, "a.md", generation)]
            );
            assert_eq!(admissions(&theirs), []);
            server.abort();
        }

        /// A dial whose row was minted in one generation and whose operation
        /// runs once the gate began the next, here begun by a handler of the
        /// test's own at the socket's row between the row's mint and the
        /// operation: the socket upgrades and hears its hello, then a
        /// `path-busy` error and a 1008 close naming it, since its attach is
        /// admitted in the generation its admit was minted in, which the gate
        /// has left. No session is loaded and nothing is admitted.
        #[tokio::test]
        async fn a_dial_minted_before_a_new_generation_hears_path_busy() {
            let (_cfg, _root, state) = note_state();
            let generation = state.workspace.gate.test_generation();
            let running = Arc::clone(&state);
            let advanced =
                move |row: Row<GetDocWs>, Query(query): Query<DocQuery>, ws: WebSocketUpgrade| {
                    let running = Arc::clone(&running);
                    async move {
                        running.workspace.gate.test_advance_generation();
                        running
                            .workspace
                            .op_doc_socket(&running, row.admit((query, ws)))
                    }
                };
            let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
            let app = assembly
                .get("/api/doc/ws", advanced)
                .with_state(Arc::clone(&state));
            let (address, server) = serve_app(app).await;
            let mut client = dial_query(address, "path=a.md&w=win-1").await;
            assert_eq!(next_texts(&mut client, 1).await, [HELLO]);
            let error = next_frame(&mut client).await;
            assert_eq!(
                error,
                json!({"type": "error", "reason": "path-busy", "message": "path busy"})
            );
            assert_policy_close(&mut client, "path-busy").await;
            assert_eq!(
                state.workspace.gate.test_generation(),
                generation + 1,
                "the handler began one generation"
            );
            assert!(
                state.workspace.docs.get("a.md").is_none(),
                "nothing attached"
            );
            assert_eq!(admissions(&state), [], "the attach was not admitted");
            server.abort();
        }

        /// A sync's admit minted in one generation and run once the gate
        /// began the next is refused at its attach: the attach is admitted in
        /// the admit's generation, which the gate has left, so it is busy at
        /// once and the exchange answers 503 `path_busy` with
        /// `Retry-After: 1`, nothing attached, pushed or flushed. No session
        /// is loaded and nothing is admitted.
        #[tokio::test]
        async fn a_sync_minted_before_a_new_generation_answers_503_path_busy() {
            let (_cfg, _root, state) = note_state();
            let admit = minted_admit::<PostDocSync>(&state, "/api/doc/sync", sync_input()).await;
            state.workspace.gate.test_advance_generation();
            let response = top_level(state.workspace.op_doc_sync(&state, admit)).await;
            let status = response.status();
            let retry_after = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let answer = body_json(response).await;
            assert_eq!(
                (status, retry_after.as_deref(), &answer["code"]),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1"),
                    &json!("path_busy")
                ),
                "{answer}"
            );
            assert!(
                state.workspace.docs.get("a.md").is_none(),
                "nothing attached"
            );
            assert_eq!(admissions(&state), [], "the attach was not admitted");
        }
    }
}

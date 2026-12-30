//! Live Excalidraw scene sessions: the `/api/scene/ws` WebSocket
//! route.
//!
//! One duplex socket per (canvas mount, scene) attachment, modeled on
//! the doc route: scene traffic is per-path and a lost frame would
//! silently diverge a peer, so every attachment gets its own lossless
//! per-socket FIFO. chan-server is the central authority in an
//! element-level last-writer-wins model: clients push `{elements,
//! appState?, files?}`, the authority merges each element by
//! Excalidraw's version/versionNonce rule and fans the accepted values
//! to the other attachments. There is no version gate, no rebase, and
//! no incremental catch-up: every (re)attach gets a full snapshot,
//! tombstones included.
//!
//! Every accepted upgrade opens with a `hello` frame, sent before the
//! session is attached. The snapshot follows it, or the `error` frame of
//! a dial this route refuses.
//!
//! The frame enums below ARE the wire contract the SPA's sceneSync
//! layer builds against; the serde tests in this module pin every tag,
//! field name, and shape. Change a pin only together with the client.

use std::sync::atomic::Ordering;
use std::sync::Arc;

#[cfg(test)]
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
#[cfg(test)]
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(test)]
use crate::extract::Query;
use crate::path_gate::moves::boards::Board;
use crate::path_gate::op::{Admit, Admitted, SceneSocket};
use crate::path_gate::scene_sessions::scene::SceneError;
use crate::path_gate::scene_sessions::{AttachError, PushError};
use crate::path_gate::session::doc::names_another_root;
#[cfg(test)]
use crate::path_gate::Row;
use crate::path_gate::TenantWorkspace;
use crate::routes::files::FileRoot;
use crate::signal::now_unix_secs;
use crate::state::AppState;

/// Query parameters for `GET /api/scene/ws`.
#[derive(Debug, Deserialize)]
pub struct SceneQuery {
    h: Option<String>,
    /// Workspace-relative POSIX path of the scene to attach.
    path: String,
    /// The attaching window's `window_id`. Presence only: it labels
    /// this attachment's cursor via the session roster (two panes of
    /// one window may attach the same scene).
    w: String,
    /// Only "1" opts into retrying a push across a whole-scene write.
    replace_retry: Option<String>,
    #[serde(rename = "move")]
    follow_move: Option<String>,
    client: Option<String>,
    resume: Option<String>,
    /// The file root the dial names. A session serves the workspace root
    /// alone, as `names_another_root` says.
    #[serde(default)]
    root: Option<FileRoot>,
    /// A draft's lifetime id. Carrying one names the draft root.
    #[serde(default)]
    draft_id: Option<String>,
}

/// The sentence of the error frame a dial hears when it names another file
/// root.
const WORKSPACE_FILES_ONLY: &str = "scene sessions serve workspace files only: \
     a draft is read and written through /api/fs with root=draft";

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum ClientFrame {
    /// Submit locally-changed elements (and optionally the whole
    /// appState object and newly-added file entries). Elements of an
    /// admitted push merge through the authority's LWW rule.
    /// `elements` is required (an appState-only push sends `[]`).
    #[serde(rename = "push")]
    Push {
        elements: Vec<Value>,
        #[serde(default, rename = "appState")]
        app_state: Option<Value>,
        #[serde(default)]
        files: Option<Value>,
    },
    #[serde(rename = "replace-seen")]
    ReplaceSeen {
        #[serde(deserialize_with = "replace_number")]
        replace: u64,
    },
    /// Local pointer moved. Canvas coordinates, client-throttled; the
    /// server stores the latest and fans to the other attachments.
    #[serde(rename = "cursor")]
    Cursor {
        x: f64,
        y: f64,
        #[serde(default)]
        tool: Option<String>,
        #[serde(default)]
        selected: Option<Vec<String>>,
    },
}

fn replace_number<'de, D: serde::Deserializer<'de>>(de: D) -> Result<u64, D::Error> {
    let value = String::deserialize(de)?;
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(serde::de::Error::custom(
            "expected a decimal replace number",
        ));
    }
    value.parse().map_err(serde::de::Error::custom)
}

/// A peer cursor as other attachments see it. `id` is the server
/// attach id, NOT the window id; `w` is the owning window, resolved to
/// a display name through the session roster.
#[derive(Debug, Serialize)]
pub(crate) struct PeerSceneCursor {
    pub(crate) id: u64,
    pub(crate) w: String,
    pub(crate) x: f64,
    pub(crate) y: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) selected: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ServerFrame {
    /// The first message of every accepted upgrade, sent before the
    /// session is attached. The page counts any frame it can parse as its
    /// socket's first and stops its attach timer there, so a snapshot that
    /// takes long to build or to send is not read as a dial that failed.
    /// The frame carries nothing else.
    #[serde(rename = "hello")]
    Hello,
    /// Full scene state: answers every attach and any hard resync.
    /// `elements` includes tombstones so a stale local element cannot
    /// win reconciliation against a delete. `mtime_ns` is the
    /// flushed-to-disk CAS token as a decimal string (the `/api/fs`
    /// convention), null when the disk state is unknown. `size` is the
    /// saved file size paired with that token, omitted when unknown.
    /// `conflicted` mirrors the retained disk-conflict state so a fresh attach can
    /// surface the resolve UI immediately.
    #[serde(rename = "snapshot")]
    Snapshot {
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<String>,
        path: String,
        version: u64,
        elements: Vec<Value>,
        #[serde(rename = "appState")]
        app_state: Value,
        files: Value,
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
        cursors: Vec<PeerSceneCursor>,
    },
    /// One accepted mutation's values, fanned to the OTHER attachments
    /// (the sender's confirmation is its `push-ok`; there is no
    /// own-echo). `appState` and `files` appear only when the mutation
    /// carried them; `version` is the session version after the
    /// commit.
    #[serde(rename = "update")]
    Update {
        version: u64,
        elements: Vec<Value>,
        #[serde(rename = "appState", skip_serializing_if = "Option::is_none")]
        app_state: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        files: Option<Value>,
    },
    /// The in-flight push merged; `version` is the session version
    /// after the merge (unchanged when every pushed element lost the
    /// merge). `changed` says whether the push changed the authority's
    /// scene: when it did, the authority is dirty until its next `flush`
    /// frame; when it did not, the push left nothing to write.
    #[serde(rename = "push-ok")]
    PushOk { version: u64, changed: bool },
    /// None of the push was applied. The live board can answer with
    /// `replace-seen` and retry. The decimal string preserves all 64 bits.
    #[serde(rename = "retry-push")]
    RetryPush { replace: String },
    /// A peer's pointer moved. Same fields as a `snapshot.cursors`
    /// entry.
    #[serde(rename = "cursor")]
    Cursor {
        id: u64,
        w: String,
        x: f64,
        y: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selected: Option<Vec<String>>,
    },
    /// A peer detached; drop its cursor.
    #[serde(rename = "cursor-gone")]
    CursorGone { id: u64 },
    /// The authority flushed to disk (`dirty: false` plus the fresh
    /// `mtime_ns` token and saved file `size`) or repeatedly failed to
    /// (an `error` message; the session stays live and the content is safe
    /// in memory and in every client). Clients stamp `savedMtimeNs` from
    /// `mtime_ns`.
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
    /// The disk side of the conflict the session holds changed: another
    /// program wrote the file again, rewrote its bytes at another time,
    /// removed it or created it, and the conflict now holds the file as it
    /// is. `active` is always true, the shape of the document socket's
    /// frame. `disk_mtime_ns` is the file's time as the conflict holds it,
    /// same encoding as `mtime_ns` elsewhere, absent for a gone file: the
    /// time an overwrite names. `disk_side` is the side's name, which an
    /// overwrite names back: an opaque string that moves whenever the side's
    /// bytes or its time do, so it tells apart two sides at one time. A
    /// conflict's start and end are not told by this frame: a snapshot's
    /// `conflicted` and a resolution's frames and answer tell them.
    #[serde(rename = "conflict")]
    Conflict {
        active: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_mtime_ns: Option<String>,
        disk_side: String,
    },
    /// The file vanished on disk. The client routes into its
    /// missing-file machinery; the server keeps the session but stops
    /// flushing and takes no push until a file is back at the path.
    #[serde(rename = "removed")]
    Removed,
    /// A provisional handoff or a proved old-path redirect. Terminal.
    #[serde(rename = "moved")]
    Moved {
        from: String,
        to: String,
        client: String,
        intent_id: String,
        done: bool,
    },
    /// Protocol error (malformed frame, bad element payload, oversized
    /// scene, a push into a session whose file is gone or that a move of its
    /// file holds), followed by the server closing this attachment.
    #[serde(rename = "error")]
    Error {
        message: String,
        reason: &'static str,
    },
    /// Registry-initiated teardown (storage reset, metadata import,
    /// shutdown).
    #[serde(rename = "closed")]
    Closed { reason: &'static str },
}

/// Largest client message the scene socket reads; tungstenite refuses a
/// longer one at its frame header, before buffering it. The scene budget
/// decides everything under it: new scenes may reach `TEXT_WRITE_LIMIT`
/// (2 MiB) and a legacy scene its own larger size, and a push carries only
/// changed elements and newly added files. Eight times the new-scene budget
/// leaves room for any push that budget can accept on an ordinary scene;
/// only a legacy scene over 16 MiB rewritten in one push meets the cap.
const SCENE_WS_MESSAGE_LIMIT: usize = 16 * 1024 * 1024;

impl TenantWorkspace {
    /// Upgrade a dial of `GET /api/scene/ws` to a drawing's socket, on the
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
    pub(crate) fn op_scene_socket(
        &self,
        state: &Arc<AppState>,
        admit: Admit<SceneSocket>,
    ) -> Response {
        let ((query, ws), expected) = match admit.verify_on(self, state) {
            Ok(Admitted {
                input, expected, ..
            }) => (input, expected),
            Err(refused) => return refused.into_response(),
        };
        // The socket's task outlives this call's borrow of the state.
        let state = Arc::clone(state);
        // A missing workspace still upgrades and answers an error FRAME
        // before closing, symmetric with attach failures: the frame's reason
        // tells the page that a redial can succeed.
        let workspace = self.snapshot().map(|(workspace, _)| workspace);
        let clients = state.client_sessions.clone();
        let holder = query.h.clone();
        let window = query.w.clone();
        // The upgrade resumes on a different task, after the request ends.
        #[cfg(test)]
        let dial = crate::path_gate::witness::origin();
        ws.max_message_size(SCENE_WS_MESSAGE_LIMIT)
            .max_frame_size(SCENE_WS_MESSAGE_LIMIT)
            .on_upgrade(move |socket| {
                crate::client_connections::serve(
                    socket,
                    clients,
                    holder,
                    window,
                    "scene",
                    move |mut socket, client| async move {
                        let _client = client;
                        // The hello is the first frame of every accepted upgrade:
                        // nothing that can take time or fail runs between the upgrade
                        // and it. The look for the workspace ran before the upgrade
                        // and its answer is read after the hello. A peer that is
                        // already gone gets no session.
                        if !send_hello(&mut socket).await {
                            return;
                        }
                        // Ahead of the workspace's answer: a tenant with no workspace
                        // tells a dial to come back, and no redial of this one can
                        // attach. The reason is the one a page stops redialing on.
                        if names_another_root(query.root, query.draft_id.as_deref()) {
                            error_close(&mut socket, WORKSPACE_FILES_ONLY, "attach-failed").await;
                            return;
                        }
                        match workspace {
                            // The socket is a top-level operation of the path
                            // gate's checks.
                            Ok(workspace) => {
                                let upgraded = scene_ws(socket, state, workspace, query, expected);
                                #[cfg(test)]
                                let upgraded = crate::path_gate::detector::fresh(dial, upgraded);
                                crate::path_gate::top_level(upgraded).await
                            }
                            Err(e) => {
                                error_close(&mut socket, &e.to_string(), "no-workspace").await
                            }
                        }
                    },
                )
            })
            .into_response()
    }
}

/// The handler of `GET /api/scene/ws` as a test mounts it on a bare route:
/// the route's own handler over a row minted for the test.
#[cfg(test)]
pub(crate) async fn api_scene_ws(
    State(state): State<Arc<AppState>>,
    query: Query<SceneQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    crate::routes::api_scene_ws(Row::test_minted(&state), State(state), query, ws).await
}

/// The socket of one drawing attachment, whose attach is admitted in the
/// generation `expected`, which the attachment keeps for its pushes.
async fn scene_ws(
    mut socket: WebSocket,
    state: Arc<AppState>,
    workspace: Arc<chan_workspace::Workspace>,
    query: SceneQuery,
    expected: u64,
) {
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);
    let board = if query.follow_move.as_deref() == Some("1") {
        let Some(client) = query
            .client
            .as_deref()
            .filter(|id| crate::path_gate::doc_sessions::valid_client(id))
        else {
            error_close(&mut socket, "invalid client id", "attach-failed").await;
            return;
        };
        Some(Board {
            client,
            resume: query.resume.as_deref() == Some("1"),
        })
    } else {
        None
    };
    let mut handle = match state
        .workspace
        .scenes
        .attach_in(&workspace, &query.path, &query.w, expected, board)
        .await
    {
        Ok(handle) => handle,
        Err(AttachError::Moved(frame)) => {
            let _ = socket.send(Message::text(frame)).await;
            let close = crate::routes::editor_close_frame(&state, false, "drawing moved");
            let _ = socket.send(Message::Close(Some(close))).await;
            return;
        }
        Err(e) => {
            // The error FRAME must precede the close: its reason is
            // what stops the page from redialing a path that cannot
            // attach, and names a drawing whose record cannot fit as the
            // doc route names such a document. A busy path's tells the page
            // to dial again.
            let reason = match e {
                AttachError::RecordTooLarge => "doc-too-large",
                AttachError::Busy => "path-busy",
                AttachError::ClientInUse => "client-id-in-use",
                AttachError::MoveUnverified => "move-unverified",
                _ => "attach-failed",
            };
            error_close(&mut socket, &e.to_string(), reason).await;
            return;
        }
    };
    // The socket holds no workspace past its attach: an open canvas must
    // not keep a storage reset or a metadata import from draining it.
    // Nothing the socket does from here reads the workspace.
    drop(workspace);
    if query.replace_retry.as_deref() == Some("1") {
        handle.enable_replace_retry();
    }
    let mut frames = handle.take_frames();
    let mut shutdown_rx = state.shutdown_rx.clone();
    // Counted until the socket ends, as a document socket is.
    let _telling = state.tenant_stop.telling();
    let mut tasks_ended = state.tenant_stop.tasks_ended();
    // Set once the tenant is told to shut down. The socket then stops
    // reading and forwards its session's frames until the close's last one
    // has gone out, and only then closes: the page hears whether its drawing
    // is kept, or lost on the server, before its transport ends. It waits
    // for that close until this instant, or until the tenant's tasks have
    // ended without it.
    let mut shutting_down: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed(), if shutting_down.is_none() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutting_down = Some(
                        tokio::time::Instant::now() + crate::routes::editor_socket_shutdown_grace(&state),
                    );
                }
            }
            msg = socket.recv(), if shutting_down.is_none() => {
                let Some(msg) = msg else { break };
                match msg {
                    Ok(Message::Text(text)) => match serde_json::from_str::<ClientFrame>(&text) {
                        Ok(ClientFrame::Push { elements, app_state, files }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            #[cfg(test)]
                            if let Some((read, resume)) = tests::PUSH_WAIT.take() {
                                let _ = read.send(());
                                let _ = resume.await;
                            }
                            if let Err(e) = handle.push(elements, app_state, files) {
                                ordered_error(&state, &mut socket, &handle, &mut frames, &e.to_string(), push_error_reason(&e)).await;
                                return;
                            }
                        }
                        Ok(ClientFrame::ReplaceSeen { replace }) => {
                            handle.replace_seen(replace);
                        }
                        Ok(ClientFrame::Cursor { x, y, tool, selected }) => {
                            state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                            handle.cursor(x, y, tool, selected);
                        }
                        Err(e) => {
                            // A frame this route cannot parse means a
                            // desynced or drifted peer: per the contract,
                            // error loudly and close, never a silent drop.
                            ordered_error(
                                &state, &mut socket, &handle, &mut frames,
                                &format!("invalid scene frame: {e}"),
                                "malformed-frame",
                            )
                            .await;
                            break;
                        }
                    },
                    // The contract is JSON text frames only; binary is a
                    // drifted peer, same loud path as malformed JSON.
                    Ok(Message::Binary(_)) => {
                        ordered_error(
                            &state, &mut socket, &handle, &mut frames,
                            "binary frames are not in the scene contract",
                            "malformed-frame",
                        )
                        .await;
                        break;
                    }
                    Ok(Message::Close(_)) => {
                        crate::routes::flush_client_close(&mut socket).await;
                        break;
                    }
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                    Err(e) => {
                        // The client's own limit error, told by name: it is
                        // permanent for this scene, and a bare drop would read
                        // as a network blip the client reconnects and resends
                        // into.
                        if exceeds_message_limit(e) {
                            ordered_error(
                                &state, &mut socket, &handle, &mut frames,
                                &format!(
                                    "scene message exceeds the {SCENE_WS_MESSAGE_LIMIT}-byte limit"
                                ),
                                "doc-too-large",
                            )
                            .await;
                        }
                        break;
                    }
                }
            }
            frame = frames.recv() => {
                match frame {
                    // Frames are pre-serialized under the session state
                    // lock; forward verbatim so per-socket order stays
                    // consistent.
                    Some(raw) => {
                        if socket.send(Message::text(raw)).await.is_err() {
                            break;
                        }
                    }
                    // Outbox senders gone: registry teardown (`closed`
                    // was the final frame, but for the process's exit
                    // over a drawing its close kept) or this attach was
                    // evicted.
                    None => {
                        let stopping = (shutting_down.is_some() || *shutdown_rx.borrow())
                            && !handle.told_closed();
                        let close =
                            crate::routes::editor_close_frame(&state, stopping, "scene session closed");
                        let _ = socket.send(Message::Close(Some(close))).await;
                        break;
                    }
                }
            }
            () = crate::routes::editor_close_unanswered(shutting_down, &mut tasks_ended),
                if shutting_down.is_some() =>
            {
                // The close's frames did not come, as for a document socket.
                // A drawing whose outcome is not known stops its board at an
                // exit too: it carries no object id, so a board that dialled
                // again would take the restarted server's scene as current.
                let stop = state.tenant_stop.kind();
                let unconfirmed = handle.unconfirmed_at_shutdown(stop);
                let stops = stop == chan_library::StopKind::Close || unconfirmed.is_some();
                if let Some(frame) = unconfirmed {
                    let _ = socket.send(Message::text(frame)).await;
                }
                if stops {
                    let closed = serde_json::to_string(&ServerFrame::Closed { reason: "shutdown" })
                        .unwrap_or_else(|_| r#"{"type":"closed","reason":"shutdown"}"#.to_string());
                    let _ = socket.send(Message::text(closed)).await;
                }
                let close = crate::routes::editor_close_frame(&state, !stops, "scene session closed");
                let _ = socket.send(Message::Close(Some(close))).await;
                break;
            }
        }
    }
    // Dropping `handle` detaches: cursor-gone fan; a 1->0 transition
    // stamps the detach grace and requests a prompt flush.
}

/// The biased read can beat an earlier answer or a terminal already
/// queued by the session. Drain that finite prefix before the close.
async fn ordered_error(
    state: &AppState,
    socket: &mut WebSocket,
    handle: &crate::path_gate::scene_sessions::SceneAttachHandle,
    frames: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    message: &str,
    reason: &'static str,
) {
    let live = handle.cut_answers(frames);
    while let Some(frame) = frames.recv().await {
        if socket.send(Message::text(frame)).await.is_err() {
            return;
        }
    }
    if live {
        error_close(socket, message, reason).await;
    } else {
        let close = crate::routes::editor_close_frame(state, false, "scene session closed");
        let _ = socket.send(Message::Close(Some(close))).await;
    }
}

/// Whether a read failed because the peer's message or frame passed the
/// socket's size limit, as opposed to a transport or protocol failure.
fn exceeds_message_limit(error: axum::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error;
    error
        .into_inner()
        .downcast_ref::<Error>()
        .is_some_and(|error| matches!(error, Error::Capacity(_)))
}

/// Map a rejected push onto the contract's `error.reason` values.
/// `doc-too-large` matches the doc route's permanent-degrade reason so
/// the client treats both sync flavors' capacity errors identically.
fn push_error_reason(e: &PushError) -> &'static str {
    match e {
        PushError::Scene(SceneError::TooLarge { .. }) => "doc-too-large",
        PushError::Scene(SceneError::Invalid(_)) => "bad-scene",
        PushError::Closed => "session-closed",
        PushError::Replaced => "scene-replaced",
        PushError::Resetting => "resetting",
        PushError::Removed => "removed",
        PushError::Moving => "moving",
    }
}

/// Send the opening `hello`. False when the peer is already gone.
async fn send_hello(socket: &mut WebSocket) -> bool {
    let frame = serde_json::to_string(&ServerFrame::Hello)
        .unwrap_or_else(|_| r#"{"type":"hello"}"#.to_string());
    socket.send(Message::text(frame)).await.is_ok()
}

/// The contract's loud goodbye: an `error` frame naming the reason,
/// then a policy-violation close. Send failures are ignored (the peer
/// may already be gone); dropping the attach handle afterwards is what
/// actually detaches.
async fn error_close(socket: &mut WebSocket, message: &str, reason: &'static str) {
    let frame = ServerFrame::Error {
        message: message.to_string(),
        reason,
    };
    let _ = socket
        .send(Message::text(serde_json::to_string(&frame).unwrap_or_else(
            |e| format!(r#"{{"type":"error","message":"serialize failed: {e}"}}"#),
        )))
        .await;
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1008,
            reason: reason.into(),
        })))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_gate::scene_sessions::SceneRegistry;
    use axum::http::StatusCode;
    use serde_json::json;
    use std::cell::Cell;
    use tempfile::TempDir;
    use tokio::sync::oneshot;

    fn enc(frame: &ServerFrame) -> String {
        serde_json::to_string(frame).expect("serialize server frame")
    }

    // ---- client -> server ----------------------------------------------

    #[test]
    fn client_push_decodes_the_pinned_shape() {
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"push","elements":[{"id":"x","version":2,"versionNonce":7}],
                "appState":{"gridSize":20},"files":{"f1":{"dataURL":"data:x"}}}"#,
        )
        .unwrap();
        match frame {
            ClientFrame::Push {
                elements,
                app_state,
                files,
            } => {
                assert_eq!(elements.len(), 1);
                assert_eq!(elements[0]["id"], "x");
                assert_eq!(app_state, Some(json!({"gridSize": 20})));
                assert_eq!(files, Some(json!({"f1": {"dataURL": "data:x"}})));
            }
            other => panic!("expected Push, got {other:?}"),
        }

        // appState and files are optional; elements is not (an
        // appState-only push sends []).
        let frame: ClientFrame = serde_json::from_str(r#"{"type":"push","elements":[]}"#).unwrap();
        let ClientFrame::Push {
            elements,
            app_state,
            files,
        } = frame
        else {
            panic!("expected Push");
        };
        assert!(elements.is_empty());
        assert!(app_state.is_none());
        assert!(files.is_none());
        assert!(
            serde_json::from_str::<ClientFrame>(r#"{"type":"push"}"#).is_err(),
            "elements is required"
        );
    }

    #[test]
    fn client_cursor_decodes_with_optional_tool_and_selection() {
        let frame: ClientFrame = serde_json::from_str(
            r#"{"type":"cursor","x":10.5,"y":-3,"tool":"freedraw","selected":["a","b"]}"#,
        )
        .unwrap();
        match frame {
            ClientFrame::Cursor {
                x,
                y,
                tool,
                selected,
            } => {
                assert_eq!(x, 10.5);
                assert_eq!(y, -3.0);
                assert_eq!(tool.as_deref(), Some("freedraw"));
                assert_eq!(selected, Some(vec!["a".to_string(), "b".to_string()]));
            }
            other => panic!("expected Cursor, got {other:?}"),
        }
        let frame: ClientFrame = serde_json::from_str(r#"{"type":"cursor","x":0,"y":0}"#).unwrap();
        let ClientFrame::Cursor { tool, selected, .. } = frame else {
            panic!("expected Cursor");
        };
        assert!(tool.is_none());
        assert!(selected.is_none());
    }

    #[test]
    fn client_unknown_or_malformed_frames_reject() {
        // Unknown tags and missing fields are protocol errors (the
        // route answers `error` + close, never a silent drop), so the
        // decode itself must fail.
        for bad in [
            r#"{"type":"nope"}"#,
            r#"{"elements":[]}"#,
            r#"{"type":"pull","version":1}"#,
            r#"{"type":"cursor","x":1}"#,
            r#"{"type":"cursor","x":"a","y":2}"#,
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
            client: None,
            path: "boards/b.excalidraw".into(),
            version: 3,
            elements: vec![json!({"id":"x","version":1,"versionNonce":2,"isDeleted":false})],
            app_state: json!({"gridSize": 20}),
            files: json!({"f1": {"dataURL": "data:x"}}),
            dirty: false,
            conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: Some("1751234567890123456".into()),
            size: None,
            cursors: vec![PeerSceneCursor {
                id: 7,
                w: "win-1".into(),
                x: 4.5,
                y: 6.0,
                tool: None,
                selected: None,
            }],
        };
        assert_eq!(
            enc(&full),
            r#"{"type":"snapshot","path":"boards/b.excalidraw","version":3,"elements":[{"id":"x","isDeleted":false,"version":1,"versionNonce":2}],"appState":{"gridSize":20},"files":{"f1":{"dataURL":"data:x"}},"dirty":false,"conflicted":false,"mtime_ns":"1751234567890123456","cursors":[{"id":7,"w":"win-1","x":4.5,"y":6.0}]}"#
        );
        // Disk state unknown (e.g. after `removed`): mtime_ns is null,
        // not omitted; the client stamps savedMtimeNs unconditionally.
        let unknown = ServerFrame::Snapshot {
            client: None,
            path: "b".into(),
            version: 0,
            elements: vec![],
            app_state: json!({}),
            files: json!({}),
            dirty: true,
            conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
            mtime_ns: None,
            size: None,
            cursors: vec![],
        };
        assert_eq!(
            enc(&unknown),
            r#"{"type":"snapshot","path":"b","version":0,"elements":[],"appState":{},"files":{},"dirty":true,"conflicted":false,"mtime_ns":null,"cursors":[]}"#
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
                client: None,
                path: "b".into(),
                version: 1,
                elements: vec![],
                app_state: json!({}),
                files: json!({}),
                dirty: true,
                conflicted: true,
                conflict_disk_mtime_ns: Some(side),
                conflict_disk_side: Some("0123456789abcdef".into()),
                mtime_ns: Some("1751234567890123456".into()),
                size: None,
                cursors: vec![],
            };
            assert_eq!(
                enc(&conflicted),
                format!(
                    r#"{{"type":"snapshot","path":"b","version":1,"elements":[],"appState":{{}},"files":{{}},"dirty":true,"conflicted":true,"conflict_disk_mtime_ns":{named},"conflict_disk_side":"0123456789abcdef","mtime_ns":"1751234567890123456","cursors":[]}}"#
                )
            );
        }
    }

    #[test]
    fn server_update_and_push_ok_pin_the_wire_shape() {
        let update = ServerFrame::Update {
            version: 4,
            elements: vec![json!({"id":"x","version":6,"versionNonce":9,"isDeleted":false})],
            app_state: None,
            files: None,
        };
        assert_eq!(
            enc(&update),
            r#"{"type":"update","version":4,"elements":[{"id":"x","isDeleted":false,"version":6,"versionNonce":9}]}"#
        );
        let full = ServerFrame::Update {
            version: 5,
            elements: vec![],
            app_state: Some(json!({"viewBackgroundColor": "#fff"})),
            files: Some(json!({"f2": {"dataURL": "data:y"}})),
        };
        assert_eq!(
            enc(&full),
            r##"{"type":"update","version":5,"elements":[],"appState":{"viewBackgroundColor":"#fff"},"files":{"f2":{"dataURL":"data:y"}}}"##
        );
        assert_eq!(
            enc(&ServerFrame::PushOk {
                version: 5,
                changed: true
            }),
            r#"{"type":"push-ok","version":5,"changed":true}"#
        );
        assert_eq!(
            enc(&ServerFrame::PushOk {
                version: 5,
                changed: false
            }),
            r#"{"type":"push-ok","version":5,"changed":false}"#
        );
    }

    #[test]
    fn server_cursor_frames_pin_the_wire_shape() {
        let moved = ServerFrame::Cursor {
            id: 7,
            w: "win-1".into(),
            x: 10.0,
            y: 20.25,
            tool: Some("selection".into()),
            selected: Some(vec!["x".into()]),
        };
        assert_eq!(
            enc(&moved),
            r#"{"type":"cursor","id":7,"w":"win-1","x":10.0,"y":20.25,"tool":"selection","selected":["x"]}"#
        );
        let bare = ServerFrame::Cursor {
            id: 7,
            w: "win-1".into(),
            x: 0.0,
            y: 0.0,
            tool: None,
            selected: None,
        };
        assert_eq!(
            enc(&bare),
            r#"{"type":"cursor","id":7,"w":"win-1","x":0.0,"y":0.0}"#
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
    fn server_conflict_pins_the_wire_shape() {
        let present = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: Some("1751234567890123456".into()),
            disk_side: "0123456789abcdef".into(),
        };
        assert_eq!(
            enc(&present),
            r#"{"type":"conflict","active":true,"disk_mtime_ns":"1751234567890123456","disk_side":"0123456789abcdef"}"#
        );
        // A conflict over a gone file names no time, and the side's name.
        let gone = ServerFrame::Conflict {
            active: true,
            disk_mtime_ns: None,
            disk_side: "0123456789abcdef".into(),
        };
        assert_eq!(
            enc(&gone),
            r#"{"type":"conflict","active":true,"disk_side":"0123456789abcdef"}"#
        );
    }

    #[test]
    fn server_lifecycle_frames_pin_the_wire_shape() {
        assert_eq!(enc(&ServerFrame::Hello), r#"{"type":"hello"}"#);
        assert_eq!(enc(&ServerFrame::Removed), r#"{"type":"removed"}"#);
        assert_eq!(
            enc(&ServerFrame::Error {
                message: "bad element".into(),
                reason: "bad-scene",
            }),
            r#"{"type":"error","message":"bad element","reason":"bad-scene"}"#
        );
        assert_eq!(
            enc(&ServerFrame::Closed { reason: "reset" }),
            r#"{"type":"closed","reason":"reset"}"#
        );
    }

    #[test]
    fn scene_query_decodes_path_and_w() {
        // Axum's Query extractor deserializes through serde exactly
        // like this; pin the parameter names the SPA puts in the URL.
        let q: SceneQuery =
            serde_json::from_str(r#"{"path":"boards/b.excalidraw","w":"win-1"}"#).unwrap();
        assert_eq!(q.path, "boards/b.excalidraw");
        assert_eq!(q.w, "win-1");
        assert!(serde_json::from_str::<SceneQuery>(r#"{"path":"a"}"#).is_err());
        assert!(serde_json::from_str::<SceneQuery>(r#"{"w":"win-1"}"#).is_err());
    }

    #[test]
    fn push_error_reasons_are_pinned() {
        assert_eq!(
            push_error_reason(&PushError::Scene(SceneError::TooLarge {
                bytes: 3,
                limit: 2
            })),
            "doc-too-large"
        );
        assert_eq!(
            push_error_reason(&PushError::Scene(SceneError::Invalid("x"))),
            "bad-scene"
        );
        assert_eq!(push_error_reason(&PushError::Closed), "session-closed");
        assert_eq!(push_error_reason(&PushError::Resetting), "resetting");
        assert_eq!(push_error_reason(&PushError::Removed), "removed");
        assert_eq!(push_error_reason(&PushError::Moving), "moving");
    }

    // ---- the socket's message limit, over a real route --------------------

    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// A tenant's state over one workspace holding an empty board.
    fn board_state() -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace
            .write_text(
                "b.excalidraw",
                r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
            )
            .unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    /// Serve the scene route over `state` on a loopback port.
    async fn serve(state: Arc<AppState>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new()
            .route("/api/scene/ws", axum::routing::get(api_scene_ws))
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
            "ws://{address}/api/scene/ws?path={path}&w=win-1"
        ))
        .await
        .expect("dial the scene route");
        client
    }

    /// Serve the scene route over one workspace holding an empty board and
    /// attach a client to it, past its hello and its opening snapshot.
    async fn attached_client() -> (TempDir, TempDir, Client, tokio::task::JoinHandle<()>) {
        let (cfg, root, state) = board_state();
        let (address, server) = serve(state).await;
        let mut client = dial(address, "b.excalidraw").await;
        let hello = next_frame(&mut client).await;
        assert_eq!(hello["type"], "hello", "{hello}");
        let snapshot = next_frame(&mut client).await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        (cfg, root, client, server)
    }

    async fn next_frame(client: &mut Client) -> Value {
        use futures::StreamExt;
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
                .await
                .expect("a frame within the deadline")
                .expect("socket open")
                .expect("frame read");
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                return serde_json::from_str(&text).expect("server frames are JSON");
            }
        }
    }

    async fn error_after_sending(bytes: usize) -> Value {
        use futures::{SinkExt, StreamExt};
        let (_cfg, _root, client, server) = attached_client().await;
        let (mut sink, mut stream) = client.split();
        // Send from its own task, as a page does, so the refusal can be read
        // while the upload is still in flight. The send itself may fail when
        // the server stops reading mid-message; the frame is the verdict.
        // Not JSON, so a message the socket reads in full is a malformed
        // frame and one it refuses at the transport is the size error.
        let upload = tokio::spawn(async move {
            let _ = sink
                .send(tokio_tungstenite::tungstenite::Message::text(
                    "x".repeat(bytes),
                ))
                .await;
        });
        let frame = loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
                .await
                .expect("a frame within the deadline")
                .expect("an error frame before the socket ends");
            let Ok(tokio_tungstenite::tungstenite::Message::Text(text)) = message else {
                panic!("expected an error frame, got {message:?}");
            };
            let frame: Value = serde_json::from_str(&text).expect("server frames are JSON");
            if frame["type"] == "error" {
                break frame;
            }
        };
        upload.abort();
        server.abort();
        frame
    }

    #[tokio::test]
    async fn a_message_at_the_limit_is_read_in_full() {
        let frame = error_after_sending(SCENE_WS_MESSAGE_LIMIT).await;
        assert_eq!(frame["reason"], "malformed-frame", "{frame}");
    }

    #[tokio::test]
    async fn a_message_past_the_limit_is_refused_by_name_before_parsing() {
        let frame = error_after_sending(SCENE_WS_MESSAGE_LIMIT + 1).await;
        assert_eq!(frame["reason"], "doc-too-large", "{frame}");
        assert!(
            frame["message"]
                .as_str()
                .is_some_and(|m| m.contains(&SCENE_WS_MESSAGE_LIMIT.to_string())),
            "the refusal names the limit: {frame}"
        );
    }

    // ---- the opening frame, over a real route -----------------------------

    const HELLO: &str = r#"{"type":"hello"}"#;

    /// The page's attach window: how long it waits for a socket's first
    /// frame before it counts the dial as failed.
    const ATTACH_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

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

    /// A drawing's dial whose path the gate does not admit by the
    /// admission's deadline, a held path or a prefix claim over it, hears its
    /// hello, a `path-busy` error and a 1008 close naming it, never
    /// `attach-failed`; a redial once the path is free attaches.
    #[tokio::test]
    async fn a_dial_of_a_busy_drawing_hears_path_busy_and_a_redial_attaches() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(Arc::clone(&state)).await;
        let held = crate::path_gate::top_level(state.workspace.gate.admit(
            crate::path_gate::Op::Attach,
            state.workspace.gate.test_generation(),
            vec!["b.excalidraw".to_owned()],
            None,
        ))
        .await
        .expect("the test holds the path");
        let (texts, close) = whole_exchange(address, "b.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "path-busy");
        let error: Value = serde_json::from_str(&texts[1]).unwrap();
        assert_eq!(error["message"], "path busy");
        drop(held);

        // A claim over the drawing's folder fences its cold attach too.
        let workspace = state.workspace.test_workspace().unwrap();
        state.workspace.docs.ensure_inventory(&workspace).await;
        let prefixes = [String::from("b.excalidraw")];
        let planned = state.workspace.docs.indexed_paths(&prefixes).unwrap();
        let claim = state
            .workspace
            .docs
            .try_claim(&prefixes, &planned)
            .unwrap()
            .expect("the test claims the drawing");
        let (texts, close) = whole_exchange(address, "b.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "path-busy");
        assert!(state.workspace.scenes.get("b.excalidraw").is_none());
        drop(claim);

        let mut client = dial(address, "b.excalidraw").await;
        assert_eq!(next_frame(&mut client).await["type"], "hello");
        assert_eq!(next_frame(&mut client).await["type"], "snapshot");
        server.abort();
    }

    /// A dial of a live drawing, which another page holds attached, is
    /// admitted to its path as a first dial is: while the path's key is held
    /// it hears its hello, a `path-busy` error and a 1008 close naming it; a
    /// redial once the key is let go hears the drawing's snapshot.
    #[tokio::test]
    async fn a_dial_of_a_live_drawing_whose_path_is_held_hears_path_busy_and_a_redial_attaches() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(Arc::clone(&state)).await;
        let mut first = dial(address, "b.excalidraw").await;
        assert_eq!(next_frame(&mut first).await["type"], "hello");
        assert_eq!(next_frame(&mut first).await["type"], "snapshot");
        assert!(
            state.workspace.scenes.get("b.excalidraw").is_some(),
            "fixture: the drawing is live"
        );

        let key = state.workspace.gate.test_hold_key("b.excalidraw").await;
        let mut busy = dial(address, "b.excalidraw").await;
        let hello = next_frame(&mut busy).await;
        let refused = next_frame(&mut busy).await;
        assert_eq!(
            (
                hello["type"].as_str(),
                refused["type"].as_str(),
                refused["reason"].as_str(),
                refused["message"].as_str(),
            ),
            (
                Some("hello"),
                Some("error"),
                Some("path-busy"),
                Some("path busy")
            ),
            "the dial of a live drawing whose path is held: {hello} {refused}"
        );
        assert_eq!(
            policy_close(&mut busy).await,
            (1008, "path-busy".to_string())
        );
        drop(key);

        let mut client = dial(address, "b.excalidraw").await;
        assert_eq!(next_frame(&mut client).await["type"], "hello");
        assert_eq!(next_frame(&mut client).await["type"], "snapshot");
        server.abort();
    }

    /// A dial of a live drawing a move has marked hears its hello, a
    /// `path-busy` error and a 1008 close naming it, with the move's io lock
    /// let go and no key of the gate in use: an admission with no key held
    /// answers at once, so nothing but the drawing's hold answers busy, and
    /// no deadline is waited out. Once the mark is taken back, a redial
    /// attaches.
    #[tokio::test]
    async fn a_dial_of_a_drawing_a_move_holds_hears_path_busy_and_a_redial_attaches() {
        let (_cfg, _root, state) = board_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let (address, server) = serve(Arc::clone(&state)).await;
        let _canvas = state
            .workspace
            .scenes
            .attach(&workspace, "b.excalidraw", "win-0")
            .await
            .unwrap();
        let (crate::path_gate::scene_sessions::MoveWrite::Marked(io), Some(leaving)) = state
            .workspace
            .scenes
            .test_write_for_move("b.excalidraw", &workspace, &state.self_writes)
            .await
        else {
            panic!("the move's write marks the drawing");
        };
        drop(io);
        let keys = state.workspace.gate.test_keys_in_use();
        let mut busy = dial(address, "b.excalidraw").await;
        let hello = next_frame(&mut busy).await;
        let refused = next_frame(&mut busy).await;
        assert_eq!(
            (
                keys,
                hello["type"].as_str(),
                refused["type"].as_str(),
                refused["reason"].as_str(),
                refused["message"].as_str(),
            ),
            (
                0,
                Some("hello"),
                Some("error"),
                Some("path-busy"),
                Some("path busy")
            ),
            "(the keys in use, the dial's first frame, its second, its reason, its message) \
             for a drawing a move holds: {hello} {refused}"
        );
        assert_eq!(
            policy_close(&mut busy).await,
            (1008, "path-busy".to_string())
        );
        leaving.settle(false);

        let mut client = dial(address, "b.excalidraw").await;
        assert_eq!(next_frame(&mut client).await["type"], "hello");
        assert_eq!(next_frame(&mut client).await["type"], "snapshot");
        server.abort();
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
                let (_cfg, _root, state) = board_state();
                let (address, server) = serve(state).await;
                // A first attach reads the board on the blocking pool. Hold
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

                let mut client = dial(address, "b.excalidraw").await;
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
                let second = next_frame(&mut client).await;
                assert_eq!(second["type"], "snapshot", "{second}");
                server.abort();
            });
    }

    #[tokio::test]
    async fn a_missing_workspace_hears_hello_then_its_error_frame_and_the_close() {
        let (address, server) = serve(crate::state::test_support::make_test_state(false)).await;
        let (texts, close) = whole_exchange(address, "b.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "no-workspace");
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_attach_hears_hello_then_its_error_frame_and_the_close() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "missing.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "attach-failed");
        server.abort();
    }

    /// A drawing whose recovery record could not be written is refused live
    /// editing with the reason a page stops for good on, as a document is:
    /// seven million backslashes in a text element take two bytes each in
    /// the file and four in each of the record's two copies, past the
    /// reader's 50 MiB limit.
    #[tokio::test]
    async fn a_drawing_whose_record_cannot_fit_hears_doc_too_large() {
        let (_cfg, root, state) = board_state();
        let text = "\\".repeat(7 * 1024 * 1024);
        let big = serde_json::json!({
            "type": "excalidraw", "version": 2, "source": "t",
            "elements": [{"id": "t", "type": "text", "version": 1, "versionNonce": 1,
                          "index": "a1", "isDeleted": false, "text": text}],
            "appState": {}, "files": {},
        })
        .to_string();
        std::fs::write(root.path().join("big.excalidraw"), big).unwrap();
        let (address, server) = serve(state).await;
        let (texts, close) = whole_exchange(address, "big.excalidraw").await;
        assert_hello_then_refusal(&texts, close, "doc-too-large");
        server.abort();
    }

    // ---- Source writes and board pushes, over both real routes ------------

    const RETRY: &str = "&replace_retry=1";

    async fn open_board(address: std::net::SocketAddr, extra: &str) -> (Client, Value) {
        let mut page = dial_query(address, &format!("path=b.excalidraw&w=win-1{extra}")).await;
        assert_eq!(next_frame(&mut page).await["type"], "hello");
        let snapshot = next_frame(&mut page).await;
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
        (page, snapshot)
    }

    #[tokio::test]
    async fn opted_in_board_snapshots_echo_their_client() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state).await;
        let (_fresh, first) = open_board(address, "&move=1&client=canvas-1").await;
        let (_again, resume) = open_board(address, "&move=1&client=canvas-1&resume=1").await;
        let (_probe, probe) = open_board(address, "&move=1&client=canvas-2&resume=1").await;
        for (frame, client) in [
            (first, "canvas-1"),
            (resume, "canvas-1"),
            (probe, "canvas-2"),
        ] {
            assert_eq!(frame["client"], client);
        }
        for query in ["", "&client=ignored", "&move=0&client=ignored&resume=1"] {
            let (_legacy, frame) = open_board(address, query).await;
            assert!(frame.get("client").is_none());
        }
        for query in ["&move=1", "&move=1&client=", "&move=1&client=bad.id"] {
            let (frames, close) = whole_exchange(address, &format!("b.excalidraw{query}")).await;
            assert_hello_then_refusal(&frames, close, "attach-failed");
        }
        server.abort();
    }

    async fn end_board(
        state: &Arc<AppState>,
    ) -> (
        crate::path_gate::scene_sessions::SceneCarry,
        chan_workspace::Landed,
    ) {
        use crate::path_gate::{self, Op};
        let path = "b.excalidraw";
        let target = "c.excalidraw";
        let gate = &state.workspace.gate;
        let scenes = &state.workspace.scenes;
        let workspace = state.workspace.test_workspace().unwrap();
        let lease = path_gate::top_level(gate.admit(
            Op::Move,
            gate.test_generation(),
            vec![path.into(), target.into()],
            None,
        ))
        .await
        .unwrap();
        let leaving = scenes.prepare_for_move(path, &lease).unwrap().unwrap();
        assert!(scenes
            .checkpoint_move(&leaving, target, &workspace, &state.self_writes, &lease)
            .await
            .unwrap());
        let image = chan_workspace::Landed::observe(&workspace, path)
            .evidence()
            .unwrap();
        scenes
            .capture_move(&leaving, target, &lease)
            .await
            .unwrap()
            .unwrap();
        let carry = scenes
            .end_move(leaving, target, "rename", &lease)
            .await
            .unwrap();
        (carry, image)
    }

    #[tokio::test]
    async fn opted_in_boards_follow_and_legacy_boards_hear_removed() {
        let (_cfg, root, state) = board_state();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = chan_workspace::move_hooks::volume(ws.root());
        let (address, server) = serve(state.clone()).await;
        let (mut opted, _) = open_board(address, "&move=1&client=board").await;
        let (mut legacy, snapshot) = open_board(address, "").await;
        assert!(snapshot.get("client").is_none());
        send_frame(&mut opted, &json!({"type":"push","elements":[]})).await;
        assert_eq!(next_frame(&mut opted).await["type"], "push-ok");
        let (carry, image) = end_board(&state).await;
        let mut hint = json!({
            "type":"moved", "from":"b.excalidraw", "to":"c.excalidraw",
            "client":"board", "intent_id":"rename", "done":false,
        });
        assert_eq!(next_frame(&mut opted).await, hint);
        assert_eq!(policy_close(&mut opted).await.0, 1000);
        let scenes = &state.workspace.scenes;
        assert!(scenes.get("c.excalidraw").is_none());
        std::fs::rename(
            root.path().join("b.excalidraw"),
            root.path().join("c.excalidraw"),
        )
        .unwrap();
        let staged = carry.stage(&image, chan_workspace::Relation::Same);
        assert!(scenes.get("c.excalidraw").is_none());
        scenes.commit_scene(&carry, staged).unwrap();
        assert_eq!(next_frame(&mut legacy).await, json!({"type":"removed"}));
        assert_eq!(policy_close(&mut legacy).await.0, 1000);
        let retry = "b.excalidraw&move=1&client=board&resume=1";
        let (frames, close) = whole_exchange(address, retry).await;
        assert_hello_then_refusal(&frames, close, "path-busy");
        scenes.release_boards("rename");
        let (frames, close) = whole_exchange(address, retry).await;
        hint["done"] = json!(true);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], HELLO);
        assert_eq!(serde_json::from_str::<Value>(&frames[1]).unwrap(), hint);
        assert_eq!(close.unwrap().0, 1000);
        let mut target = dial(address, "c.excalidraw&move=1&client=board&resume=1").await;
        assert_eq!(next_frame(&mut target).await["type"], "hello");
        let snapshot = next_frame(&mut target).await;
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["client"], "board");
        server.abort();
    }

    type PushWait = (oneshot::Sender<()>, oneshot::Receiver<()>);

    thread_local! {
        pub(super) static PUSH_WAIT: Cell<Option<PushWait>> = const { Cell::new(None) };
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_legacy_board_hears_queued_frames_before_a_push_error() {
        for outcome in ["committed", "aborted", "moving"] {
            let (_cfg, _root, state) = board_state();
            let (address, server) = serve(state.clone()).await;
            let (mut page, _) = open_board(address, "").await;
            let workspace = state.workspace.test_workspace().unwrap();
            let scenes = &state.workspace.scenes;
            let peer = scenes
                .attach(&workspace, "b.excalidraw", "peer")
                .await
                .unwrap();
            let (carry, image) = end_board(&state).await;
            // A socket write need not make the server's read ready before
            // the queued terminal closes the transport. Hold the decoded
            // push until its earlier answers are waiting in the outbox.
            let (signal, read) = oneshot::channel();
            let (resume, held) = oneshot::channel();
            PUSH_WAIT.set(Some((signal, held)));
            send_frame(&mut page, &json!({"type":"push", "elements":[]})).await;
            tokio::time::timeout(std::time::Duration::from_secs(30), read)
                .await
                .expect("the socket reads the push")
                .unwrap();
            peer.cursor(1., 2., None, None);
            match outcome {
                "committed" => scenes
                    .commit_scene(&carry, carry.stage(&image, chan_workspace::Relation::Same))
                    .unwrap(),
                "aborted" => scenes.abort_scene(&carry).unwrap(),
                _ => {}
            }
            resume.send(()).unwrap();
            assert_eq!(next_frame(&mut page).await["type"], "cursor");
            match outcome {
                "committed" => assert_eq!(next_frame(&mut page).await, json!({"type":"removed"})),
                "aborted" => {}
                _ => assert_eq!(next_frame(&mut page).await["reason"], "moving"),
            }
            let (code, _) = policy_close(&mut page).await;
            assert_eq!(code, if outcome == "moving" { 1008 } else { 1000 });
            server.abort();
        }
    }

    #[tokio::test]
    async fn only_an_opted_in_drawing_hears_move_unverified_at_a_held_path() {
        use crate::path_gate::moves::filter::Coverage;

        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(Arc::clone(&state)).await;
        let gate = &state.workspace.gate;
        for (coverage, legacy, opted_in) in [
            (
                Coverage::Held("id".into()),
                "attach-failed",
                "move-unverified",
            ),
            (Coverage::Pending("group".into()), "path-busy", "path-busy"),
        ] {
            assert!(gate.filter.replace(
                gate.test_generation(),
                vec![("b.excalidraw".into(), coverage)],
                None
            ));
            for (query, reason) in [("", legacy), ("&move=1&client=canvas", opted_in)] {
                let (frames, close) =
                    whole_exchange(address, &format!("b.excalidraw{query}")).await;
                assert_hello_then_refusal(&frames, close, reason);
                assert!(state.workspace.scenes.get("b.excalidraw").is_none());
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn fresh_reuse_of_a_bound_board_client_is_refused() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(Arc::clone(&state)).await;
        let (_first, _) = open_board(address, "&move=1&client=canvas").await;
        let session = state.workspace.scenes.get("b.excalidraw").unwrap();
        let (frames, close) = whole_exchange(address, "b.excalidraw&move=1&client=canvas").await;
        assert_hello_then_refusal(&frames, close, "client-id-in-use");
        assert_eq!(
            serde_json::from_str::<Value>(&frames[1]).unwrap()["message"],
            "client id already bound"
        );
        assert_eq!(session.attach_count(), 1);
        let (_resumed, frame) = open_board(address, "&move=1&client=canvas&resume=1").await;
        assert_eq!(frame["client"], "canvas");
        assert_eq!(session.attach_count(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn a_scene_attach_at_a_removed_drawing_answers_busy_on_a_failed_look() {
        use crate::path_gate::moves::presence_fault::{assert_consumed, inject, Fault};
        use chan_workspace::{WatchEvent, WatchKind, WorkspaceGeneration};
        let (cfg, root, state) = board_state();
        let (address, server) = serve(Arc::clone(&state)).await;
        let (_first, _) = open_board(address, "").await;
        let path = "b.excalidraw";
        let session = state.workspace.scenes.get(path).unwrap();
        let workspace = state.workspace.test_workspace().unwrap();
        let seed = std::fs::read(root.path().join(path)).unwrap();
        std::fs::remove_file(root.path().join(path)).unwrap();
        state
            .workspace
            .scenes
            .reconcile_event(
                &workspace,
                WatchEvent::file(WatchKind::Removed, path, WorkspaceGeneration::default()),
            )
            .await;
        session.test_backdate_pending_removal();
        state.workspace.scenes.reconcile_pending(&workspace).await;
        assert!(session.is_removed());

        let busy = || async {
            let (frames, close) =
                whole_exchange(address, "b.excalidraw&move=1&client=canvas").await;
            assert_hello_then_refusal(&frames, close, "path-busy");
            assert!(session.is_removed());
            assert_eq!(session.attach_count(), 1);
        };
        for fault in [
            Fault::Classify,
            Fault::Root,
            Fault::Recheck,
            Fault::Cancelled,
        ] {
            inject(&workspace, path, fault);
            busy().await;
            assert_consumed(&workspace, path);
        }
        let parked = cfg.path().join("parked");
        std::fs::rename(root.path(), &parked).unwrap();
        busy().await;
        std::fs::create_dir(root.path()).unwrap();
        busy().await;
        std::fs::remove_dir(root.path()).unwrap();
        std::fs::rename(parked, root.path()).unwrap();
        let (mut absent, snapshot) = open_board(address, "&move=1&client=canvas").await;
        assert_eq!(snapshot["client"], "canvas");
        assert_eq!(next_frame(&mut absent).await["type"], "removed");
        assert!(session.is_removed());
        std::fs::create_dir(root.path().join(path)).unwrap();
        let (mut directory, _) = open_board(address, "").await;
        assert_eq!(next_frame(&mut directory).await["type"], "removed");
        assert!(session.is_removed());
        std::fs::remove_dir(root.path().join(path)).unwrap();
        std::fs::write(root.path().join(path), seed).unwrap();
        let (_back, _) = open_board(address, "").await;
        assert!(!session.is_removed());
        assert_eq!(session.attach_count(), 4);
        server.abort();
    }

    async fn send_frame(page: &mut Client, frame: &Value) {
        use futures::SinkExt;
        page.send(tokio_tungstenite::tungstenite::Message::text(
            frame.to_string(),
        ))
        .await
        .unwrap();
    }

    /// A Source save names the time and version the page took from its board.
    async fn source_put(
        state: &Arc<AppState>,
        snapshot: &Value,
        text: String,
        want: StatusCode,
    ) -> Value {
        use tower::ServiceExt;
        let uri = format!(
            "/api/fs/b.excalidraw?expected_mtime_ns={}&authority_version={}",
            snapshot["mtime_ns"].as_str().unwrap(),
            snapshot["version"].as_u64().unwrap(),
        );
        let answer = crate::router(state.clone())
            .oneshot(
                axum::http::Request::put(uri)
                    .header(
                        axum::http::header::CONTENT_TYPE,
                        "text/plain; charset=utf-8",
                    )
                    .body(axum::body::Body::from(text))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = answer.status();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(status, want, "{}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    }

    fn drawing(elements: Value) -> String {
        json!({
            "type":"excalidraw", "version":2, "source":"t", "elements":elements,
            "appState":{}, "files":{}
        })
        .to_string()
    }

    fn label(text: &str, version: u64, nonce: u64) -> Value {
        json!({"id":"label", "type":"text", "text":text, "index":"a1",
               "version":version, "versionNonce":nonce, "isDeleted":false})
    }

    fn add_stroke() -> Value {
        json!({"type":"push", "elements":[
            {"id":"stroke", "type":"freedraw", "index":"a2", "version":1, "versionNonce":1}
        ]})
    }

    /// Hold the board's final message and the close behind the HTTP save.
    /// The reply establishes that the server has processed the late push
    /// before the test inspects the authority, disk and a new attachment.
    async fn delayed_push(extra: &str, nonce: u64) {
        let (_cfg, _root, state) = board_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let x = json!({"id":"x","type":"rectangle","index":"a3","version":1,"versionNonce":2,"isDeleted":false});
        workspace
            .write_text("b.excalidraw", &drawing(json!([label("initial", 2, 5), x])))
            .unwrap();
        let (address, server) = serve(state.clone()).await;
        let (mut page, opening) = open_board(address, extra).await;
        let session = state.workspace.scenes.get("b.excalidraw").unwrap();
        session.set_replace_nonce_for_test(7);
        let mut held = add_stroke();
        held["elements"]
            .as_array_mut()
            .unwrap()
            .push(label("board label", 3, nonce));
        held["appState"] = json!({"gridSize":20});
        held["files"] = json!({"f":{"dataURL":"data:x"}});

        let text = drawing(json!([label("typed label", 3, nonce), x]));
        let written = source_put(&state, &opening, text, StatusCode::OK).await;
        let expected = json!([label("typed label", 3, 7), x]);
        assert_eq!(next_frame(&mut page).await["type"], "update");
        assert_eq!(next_frame(&mut page).await["type"], "flush");
        let before = session.http_read_view();
        assert_eq!(written["authority_version"], before.authority_version);
        assert_eq!(
            serde_json::from_str::<Value>(&before.content).unwrap()["elements"],
            expected
        );

        send_frame(&mut page, &held).await;
        let reply = next_frame(&mut page).await;
        let after = session.http_read_view();
        assert_eq!(
            serde_json::from_str::<Value>(&after.content).unwrap()["elements"],
            expected,
            "late push nonce {nonce}, reply {reply}"
        );
        assert_eq!(after.authority_version, before.authority_version);
        assert_eq!(after.disk_mtime_ns, before.disk_mtime_ns);
        assert_eq!(after.content, before.content);
        assert_eq!(workspace.read_text("b.excalidraw").unwrap(), before.content);
        if extra == RETRY {
            assert_eq!(reply, json!({"type":"retry-push","replace":"1"}));
        } else {
            assert_eq!(reply["type"], "error", "{reply}");
            assert_eq!(reply["reason"], "scene-replaced", "{reply}");
            assert_eq!(
                policy_close(&mut page).await,
                (1008, "scene-replaced".into())
            );
        }
        let (_fresh, snapshot) = open_board(address, extra).await;
        assert_eq!(snapshot["elements"], expected);
        assert_eq!(snapshot["version"], before.authority_version);
        assert_eq!(snapshot["dirty"], false);
        assert_eq!(snapshot["appState"], json!({}));
        assert_eq!(snapshot["files"], json!({}));
        server.abort();
    }

    #[tokio::test]
    async fn source_put_precedes_delayed_push_lower_nonce() {
        delayed_push(RETRY, 1).await;
    }

    #[tokio::test]
    async fn source_put_precedes_delayed_push_equal_nonce() {
        delayed_push(RETRY, 7).await;
    }

    #[tokio::test]
    async fn source_put_precedes_delayed_push_higher_nonce() {
        delayed_push(RETRY, 9).await;
    }

    #[tokio::test]
    async fn source_put_precedes_delayed_push_legacy_lower_nonce() {
        delayed_push("", 1).await;
    }

    #[tokio::test]
    async fn source_put_precedes_delayed_push_legacy_equal_nonce() {
        delayed_push("", 7).await;
    }

    #[tokio::test]
    async fn source_put_precedes_delayed_push_legacy_higher_nonce() {
        delayed_push("", 9).await;
    }

    #[tokio::test]
    async fn equal_put_fences_unseen_add() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state.clone()).await;
        let (mut page, opening) = open_board(address, RETRY).await;
        let held = add_stroke();
        let disk = state
            .workspace
            .test_workspace()
            .unwrap()
            .read_text("b.excalidraw")
            .unwrap();
        let written = source_put(&state, &opening, format!(" {disk}\n"), StatusCode::OK).await;
        assert_eq!(written["authority_version"], opening["version"]);
        send_frame(&mut page, &held).await;
        let reply = next_frame(&mut page).await;
        let (_fresh, snapshot) = open_board(address, RETRY).await;
        assert_eq!(snapshot["elements"], json!([]), "{snapshot}");
        assert_eq!(snapshot, opening);
        assert_eq!(reply, json!({"type":"retry-push","replace":"1"}));
        server.abort();
    }

    #[test]
    fn replace_retry_wire_uses_decimal_strings() {
        let query: SceneQuery =
            serde_json::from_str(r#"{"path":"b.excalidraw","w":"win-1","replace_retry":"1"}"#)
                .unwrap();
        assert_eq!(query.replace_retry.as_deref(), Some("1"));
        assert_eq!(
            enc(&ServerFrame::RetryPush {
                replace: "18446744073709551615".into()
            }),
            r#"{"type":"retry-push","replace":"18446744073709551615"}"#
        );
        let seen: ClientFrame =
            serde_json::from_str(r#"{"type":"replace-seen","replace":"18446744073709551615"}"#)
                .unwrap();
        assert!(matches!(
            seen,
            ClientFrame::ReplaceSeen { replace: u64::MAX }
        ));
        assert_eq!(push_error_reason(&PushError::Replaced), "scene-replaced");
    }

    async fn receipt(page: &mut Client, replace: &str) {
        send_frame(page, &json!({"type":"replace-seen","replace":replace})).await;
    }

    async fn expect_retry(page: &mut Client, replace: &str) {
        assert_eq!(
            next_frame(page).await,
            json!({"type":"retry-push","replace":replace})
        );
    }

    async fn expect_ack(page: &mut Client, version: u64) {
        assert_eq!(
            next_frame(page).await,
            json!({"type":"push-ok","version":version,"changed":true})
        );
    }

    /// Keep the version and disk time as a page does for the next save.
    async fn read_source_write(page: &mut Client) -> Value {
        let update = next_frame(page).await;
        assert_eq!(update["type"], "update", "{update}");
        let flush = next_frame(page).await;
        assert_eq!(flush["type"], "flush", "{flush}");
        assert_eq!(flush["dirty"], false);
        json!({"version":update["version"], "mtime_ns":flush["mtime_ns"]})
    }

    #[tokio::test]
    async fn replace_retry_is_per_attachment() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state.clone()).await;
        let (mut board, opening) = open_board(address, RETRY).await;
        let (mut pane, _) = open_board(address, RETRY).await;
        state
            .workspace
            .scenes
            .get("b.excalidraw")
            .unwrap()
            .set_replace_nonce_for_test(7);
        let first = drawing(json!([label("first", 2, 5)]));
        source_put(&state, &opening, first, StatusCode::OK).await;

        // Send before reading the write. The challenge follows the update
        // even for a pane that sent a receipt without being challenged.
        let winner = label("board", 3, 1);
        let push = json!({"type":"push","elements":[winner]});
        send_frame(&mut board, &push).await;
        receipt(&mut pane, "1").await;
        send_frame(&mut pane, &add_stroke()).await;
        let first = read_source_write(&mut board).await;
        assert_eq!(read_source_write(&mut pane).await, first);
        expect_retry(&mut board, "1").await;
        expect_retry(&mut pane, "1").await;

        // A second write overtakes the answer. A receipt for the first
        // write cannot answer the second, nor can guessing its number.
        let second = drawing(json!([label("second", 3, 8)]));
        source_put(&state, &first, second, StatusCode::OK).await;
        receipt(&mut board, "1").await;
        send_frame(&mut board, &push).await;
        receipt(&mut pane, "2").await;
        send_frame(&mut pane, &add_stroke()).await;
        let second = read_source_write(&mut board).await;
        assert_eq!(read_source_write(&mut pane).await, second);
        expect_retry(&mut board, "2").await;
        expect_retry(&mut pane, "2").await;

        let (mut fresh, snapshot) = open_board(address, RETRY).await;
        let version = second["version"].as_u64().unwrap();
        assert_eq!(snapshot["elements"], json!([label("second", 3, 7)]));
        // A new attachment has no mark. A receipt on it is a no-op.
        send_frame(&mut fresh, &json!({"type":"push","elements":[]})).await;
        assert_eq!(
            next_frame(&mut fresh).await,
            json!({"type":"push-ok","changed":false,"version":version})
        );
        receipt(&mut fresh, "2").await;
        // Even after this socket has heard a challenge, the receipt must
        // identify its current write. A cursor cannot serve as a receipt.
        receipt(&mut board, "1").await;
        send_frame(&mut board, &json!({"type":"cursor","x":3,"y":5})).await;
        for peer in [&mut pane, &mut fresh] {
            assert_eq!(next_frame(peer).await["type"], "cursor");
        }
        send_frame(&mut board, &push).await;
        expect_retry(&mut board, "2").await;
        receipt(&mut board, "2").await;
        send_frame(&mut board, &push).await;
        expect_ack(&mut board, version + 1).await;
        for peer in [&mut pane, &mut fresh] {
            assert_eq!(
                next_frame(peer).await,
                json!({"type":"update","version":version+1,"elements":[winner]})
            );
        }

        // Same window, different attachment. Neither the other pane's
        // receipt nor its accepted mutation clears this one's mark.
        send_frame(&mut pane, &add_stroke()).await;
        expect_retry(&mut pane, "2").await;
        receipt(&mut pane, "2").await;
        send_frame(&mut pane, &add_stroke()).await;
        expect_ack(&mut pane, version + 2).await;
        for peer in [&mut board, &mut fresh] {
            let update = next_frame(peer).await;
            assert_eq!(update["type"], "update");
            assert_eq!(update["elements"][0]["id"], "stroke");
            assert_eq!(update["version"], version + 2);
        }
        server.abort();
    }

    #[tokio::test]
    async fn push_before_put_moves_the_version_and_the_ack_precedes_the_update() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state.clone()).await;
        let (mut board, opening) = open_board(address, RETRY).await;
        let (mut peer, mut current) = open_board(address, RETRY).await;
        send_frame(&mut board, &add_stroke()).await;
        // The peer sees the push before either PUT. Leave its sender's
        // answer unread until both requests have returned.
        let update = next_frame(&mut peer).await;
        assert_eq!(update["type"], "update");
        current["version"] = update["version"].clone();
        let version = current["version"].as_u64().unwrap();
        let typed = drawing(json!([label("typed", 1, 7)]));
        source_put(&state, &opening, typed.clone(), StatusCode::CONFLICT).await;
        let written = source_put(&state, &current, typed, StatusCode::OK).await;
        expect_ack(&mut board, version).await;
        let saved = read_source_write(&mut board).await;
        assert_eq!(saved["version"], written["authority_version"]);

        // A new ID that Source retyped and a known deletion must both
        // stand, even against higher clocks on the old board.
        let mut held = add_stroke();
        held["elements"][0]["version"] = json!(10);
        held["elements"]
            .as_array_mut()
            .unwrap()
            .push(label("board", 10, 1));
        send_frame(&mut board, &held).await;
        expect_retry(&mut board, "1").await;
        let (_fresh, snapshot) = open_board(address, RETRY).await;
        assert_eq!(snapshot["elements"][0], label("typed", 1, 7));
        assert_eq!(snapshot["elements"][1]["id"], "stroke");
        assert_eq!(snapshot["elements"][1]["isDeleted"], true);
        assert_eq!(snapshot["version"], saved["version"]);
        assert_eq!(snapshot["dirty"], false);
        server.abort();
    }

    #[tokio::test]
    async fn refused_puts_neither_add_nor_clear_a_replace_mark() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state.clone()).await;
        let (mut marked, opening) = open_board(address, RETRY).await;
        source_put(&state, &opening, drawing(json!([])), StatusCode::OK).await;
        let (mut fresh, _) = open_board(address, RETRY).await;
        let mut stale = opening.clone();
        stale["version"] = json!(opening["version"].as_u64().unwrap() + 1);
        source_put(
            &state,
            &stale,
            drawing(json!([label("other", 1, 1)])),
            StatusCode::CONFLICT,
        )
        .await;
        source_put(&state, &opening, "not json".into(), StatusCode::BAD_REQUEST).await;
        // Fits on the wire, exceeds the scene's budget when the missing
        // clock and deletion fields are filled in during admission.
        let limit = chan_workspace::TEXT_WRITE_LIMIT as usize;
        let large = json!({"elements":[{"id":"big","text":"x".repeat(limit - 48)}]}).to_string();
        assert!(large.len() < limit);
        source_put(&state, &opening, large, StatusCode::PAYLOAD_TOO_LARGE).await;
        send_frame(&mut marked, &add_stroke()).await;
        expect_retry(&mut marked, "1").await;
        send_frame(&mut fresh, &add_stroke()).await;
        expect_ack(&mut fresh, opening["version"].as_u64().unwrap() + 1).await;
        assert_eq!(next_frame(&mut marked).await["type"], "update");
        server.abort();
    }

    #[tokio::test]
    async fn applied_put_fences_even_when_its_flush_fails() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state.clone()).await;
        let (mut board, opening) = open_board(address, RETRY).await;
        let session = state.workspace.scenes.get("b.excalidraw").unwrap();
        session.test_fail_after_preflight();
        let typed = drawing(json!([label("typed", 1, 7)]));
        let failed = source_put(&state, &opening, typed, StatusCode::SERVICE_UNAVAILABLE).await;
        assert_eq!(failed["code"], "write_unflushed", "{failed}");
        assert_eq!(next_frame(&mut board).await["type"], "update");
        let flush = next_frame(&mut board).await;
        assert_eq!(flush["type"], "flush");
        assert!(flush["error"].is_string());
        let applied = session.http_read_view();
        assert_eq!(
            serde_json::from_str::<Value>(&applied.content).unwrap()["elements"],
            json!([label("typed", 1, 7)])
        );
        send_frame(&mut board, &add_stroke()).await;
        expect_retry(&mut board, "1").await;
        assert_eq!(
            session.http_read_view().authority_version,
            applied.authority_version
        );
        assert_eq!(session.authority_view().0, applied.content);
        server.abort();
    }

    #[tokio::test]
    async fn legacy_push_after_equal_put_closes_and_the_redial_can_push() {
        for extra in [
            "",
            "&replace_retry=",
            "&replace_retry=0",
            "&replace_retry=unknown",
        ] {
            expect_replaced_close(extra, 0).await;
        }
    }

    #[tokio::test]
    async fn exhausted_replace_numbers_require_a_new_attachment() {
        for prior in [u64::MAX - 1, u64::MAX] {
            expect_replaced_close(RETRY, prior).await;
        }
    }

    async fn expect_replaced_close(extra: &str, prior: u64) {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state.clone()).await;
        let (mut board, opening) = open_board(address, extra).await;
        let session = state.workspace.scenes.get("b.excalidraw").unwrap();
        session.set_replace_id_for_test(prior);
        source_put(&state, &opening, drawing(json!([])), StatusCode::OK).await;
        receipt(&mut board, &prior.saturating_add(1).to_string()).await;
        send_frame(&mut board, &add_stroke()).await;
        let error = next_frame(&mut board).await;
        assert_eq!(error["type"], "error");
        assert_eq!(error["reason"], "scene-replaced");
        assert_eq!(
            policy_close(&mut board).await,
            (1008, "scene-replaced".into())
        );
        let (mut redial, snapshot) = open_board(address, extra).await;
        assert_eq!(snapshot, opening);
        send_frame(&mut redial, &add_stroke()).await;
        expect_ack(&mut redial, opening["version"].as_u64().unwrap() + 1).await;
        server.abort();
    }

    #[tokio::test]
    async fn malformed_replace_receipt_closes_the_socket() {
        let (_cfg, _root, state) = board_state();
        let (address, server) = serve(state).await;
        for replace in [
            json!(""),
            json!("+1"),
            json!("-1"),
            json!("1x"),
            json!("18446744073709551616"),
            json!(1),
        ] {
            let (mut board, _) = open_board(address, RETRY).await;
            send_frame(
                &mut board,
                &json!({"type":"replace-seen","replace":replace}),
            )
            .await;
            let error = next_frame(&mut board).await;
            assert_eq!(error["type"], "error", "{replace}");
            assert_eq!(error["reason"], "malformed-frame", "{replace}");
            assert_eq!(
                policy_close(&mut board).await,
                (1008, "malformed-frame".into())
            );
        }
        server.abort();
    }

    // ---- a push into a session in the removed state, over a real route ----

    /// The answer to the push a board just sent, the first frame that answers
    /// a push (`push-ok` or `error`), and after an `error` the close that
    /// follows it, by code and reason.
    async fn answer_to_push(client: &mut Client) -> (Value, Option<(u16, String)>) {
        let answer = loop {
            let frame = next_frame(client).await;
            if matches!(frame["type"].as_str(), Some("push-ok" | "error")) {
                break frame;
            }
        };
        if answer["type"] != "error" {
            return (answer, None);
        }
        (answer, Some(policy_close(client).await))
    }

    async fn policy_close(client: &mut Client) -> (u16, String) {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message as Sent;
        let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
            .await
            .expect("the close within the deadline");
        match close {
            Some(Ok(Sent::Close(Some(frame)))) => (u16::from(frame.code), frame.reason.to_string()),
            other => panic!("expected the policy close, got {other:?}"),
        }
    }

    /// A board pushes into a drawing session in the removed state: one
    /// attached as another program deletes its file, which pushes before it
    /// reads the `removed` the session fanned, and one that dials after the
    /// file went and pushes what it holds at its snapshot, before it reads
    /// the `removed` that follows. Each push is refused by that name and
    /// taken in no part, and the session stays removed with its scene and
    /// version: nothing is written, and no file comes back.
    #[tokio::test]
    async fn a_drawing_push_into_a_removed_session_is_refused_as_removed() {
        use chan_workspace::{WatchEvent, WatchKind};
        use futures::SinkExt;
        let mut outcomes = Vec::new();
        for dials_after_the_removal in [false, true] {
            let (_cfg, root, state) = board_state();
            let (address, server) = serve(state.clone()).await;
            let mut first = dial(address, "b.excalidraw").await;
            assert_eq!(next_frame(&mut first).await["type"], "hello");
            assert_eq!(next_frame(&mut first).await["type"], "snapshot");
            let workspace = state.workspace.test_workspace().unwrap();
            let session = state
                .workspace
                .scenes
                .get("b.excalidraw")
                .expect("the session lives");
            let (scene, version) = (
                session.authority_view().0,
                session.http_read_view().authority_version,
            );
            std::fs::remove_file(root.path().join("b.excalidraw")).unwrap();
            let removed = WatchEvent::file(
                WatchKind::Removed,
                "b.excalidraw",
                chan_workspace::WorkspaceGeneration::default(),
            );
            state
                .workspace
                .scenes
                .reconcile_event(&workspace, removed)
                .await;
            session.test_backdate_pending_removal();
            state.workspace.scenes.reconcile_pending(&workspace).await;
            assert!(session.is_removed(), "fixture: the session is removed");
            let (mut board, _first) = if dials_after_the_removal {
                let mut board = dial(address, "b.excalidraw").await;
                assert_eq!(next_frame(&mut board).await["type"], "hello");
                let snapshot = next_frame(&mut board).await;
                assert!(
                    snapshot["type"] == "snapshot" && snapshot["mtime_ns"].is_null(),
                    "fixture: a snapshot that names no file: {snapshot}"
                );
                (board, Some(first))
            } else {
                (first, None)
            };

            board
                .send(tokio_tungstenite::tungstenite::Message::text(
                    json!({
                        "type": "push",
                        "elements": [{"id": "typed", "type": "rectangle", "version": 1,
                                      "versionNonce": 1, "index": "a1", "isDeleted": false}],
                    })
                    .to_string(),
                ))
                .await
                .expect("send the push");
            let (answer, close) = answer_to_push(&mut board).await;
            crate::path_gate::scene_sessions::flush_session(
                &session,
                &workspace,
                &crate::self_writes::SelfWrites::new(),
            )
            .await;
            let view = session.http_read_view();
            outcomes.push((
                dials_after_the_removal,
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                close,
                session.is_removed(),
                session.authority_view().0 == scene,
                view.authority_version == version,
                view.disk_mtime_ns,
                root.path().join("b.excalidraw").exists(),
            ));
            server.abort();
        }
        let refused = |dials_after_the_removal| {
            (
                dials_after_the_removal,
                Some("error".to_string()),
                Some("removed".to_string()),
                Some((1008, "removed".to_string())),
                true,
                true,
                true,
                None,
                false,
            )
        };
        assert_eq!(
            outcomes,
            [refused(false), refused(true)],
            "(dials after the removal, the answer, its reason, the close, and after a flush \
             (removed, the scene as it was, the version as it was, file time, a file at the \
             path))"
        );
    }

    // ---- a push while a move holds the file, over a real route ------------

    async fn move_response(state: Arc<AppState>, from: &str, to: &str) -> axum::response::Response {
        use tower::ServiceExt;
        let body = json!({ "from": from, "to": to }).to_string();
        crate::router(state)
            .oneshot(
                axum::http::Request::post("/api/move")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn post_move(state: Arc<AppState>, from: &str, to: &str) -> StatusCode {
        move_response(state, from, to).await.status()
    }

    #[tokio::test]
    async fn a_durable_move_renews_both_live_boards_and_keeps_a_failed_relationship() {
        let (_cfg, root, state) = board_state();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = chan_workspace::move_hooks::volume(ws.root());
        let (address, server) = serve(state.clone()).await;
        let (from, to) = ("b.excalidraw", "c.excalidraw");
        let (mut one, _) = open_board(address, "&move=1&client=one").await;
        let (mut two, _) = open_board(address, "&move=1&client=two").await;
        let (mut legacy, _) = open_board(address, "").await;
        send_frame(&mut one, &add_stroke()).await;
        expect_ack(&mut one, 1).await;
        let scenes = &state.workspace.scenes;
        let accepted = scenes.get(from).unwrap().authority_view().0;
        let before = ws.read_text(from).unwrap();
        assert_ne!(before, accepted);

        let answer = move_response(state.clone(), from, to).await;
        let status = answer.status();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let id = body["items"][0]["intent_id"].as_str().unwrap();
        let moved = |client: &str, done| {
            json!({
                "type":"moved", "from":from, "to":to, "client":client, "intent_id":id, "done":done
            })
        };
        for page in [&mut two, &mut legacy] {
            assert_eq!(next_frame(page).await["type"], "update");
        }
        for (page, expected) in [
            (&mut one, moved("one", false)),
            (&mut two, moved("two", false)),
            (&mut legacy, json!({"type":"removed"})),
        ] {
            assert_eq!(next_frame(page).await, expected);
            assert_eq!(policy_close(page).await.0, 1000);
        }
        assert!(scenes.get(from).is_none());
        assert_eq!(scenes.get(to).unwrap().authority_view().0, accepted);
        assert_eq!(ws.read_text(to).unwrap(), before);
        scenes.flush_pass(&ws, &state.self_writes).await;
        assert_eq!(ws.read_text(to).unwrap(), accepted);
        let resume = |path: &str, client: &str| format!("{path}&move=1&client={client}&resume=1");
        for client in ["one", "two"] {
            let (frames, close) = whole_exchange(address, &resume(from, client)).await;
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0], HELLO);
            assert_eq!(
                serde_json::from_str::<Value>(&frames[1]).unwrap(),
                moved(client, true)
            );
            assert_eq!(close.unwrap().0, 1000);
            let mut page = dial(address, &resume(to, client)).await;
            assert_eq!(next_frame(&mut page).await["type"], "hello");
            let snapshot = next_frame(&mut page).await;
            assert_eq!(snapshot["type"], "snapshot");
            assert_eq!(snapshot["client"], client);
            assert_eq!(snapshot["elements"][0]["id"], "stroke");
            assert_eq!(snapshot["version"], 1);
            assert_eq!(snapshot["dirty"], false);
        }

        // Retain the original inode so even identical bytes cannot make
        // the new file a continuation. Returning the original later must
        // not make the failed relationship trustworthy on another move.
        let parked = root.path().join("parked");
        std::fs::rename(root.path().join(to), &parked).unwrap();
        ws.write_text(to, &accepted).unwrap();
        for (source, target) in [(to, "d.excalidraw"), ("d.excalidraw", "e.excalidraw")] {
            if source != to {
                std::fs::rename(&parked, root.path().join(source)).unwrap();
            }
            assert_eq!(
                post_move(state.clone(), source, target).await,
                StatusCode::OK
            );
            for client in ["one", "two"] {
                for path in [source, target] {
                    let (frames, close) = whole_exchange(address, &resume(path, client)).await;
                    assert_hello_then_refusal(&frames, close, "move-unverified");
                }
            }
            assert_eq!(scenes.get(target).unwrap().attach_count(), 0);
        }
        server.abort();
    }

    #[tokio::test]
    async fn a_collision_after_a_board_hint_restores_the_source_and_its_prior_redirect() {
        let (_cfg, _root, state) = board_state();
        let ws = state.workspace.test_workspace().unwrap();
        let _volume = chan_workspace::move_hooks::volume(ws.root());
        let (address, server) = serve(state.clone()).await;
        let (first, second) = ("b.excalidraw", "c.excalidraw");
        let (mut board, _) = open_board(address, "&move=1&client=canvas").await;
        send_frame(&mut board, &add_stroke()).await;
        expect_ack(&mut board, 1).await;
        let accepted = state
            .workspace
            .scenes
            .get(first)
            .unwrap()
            .authority_view()
            .0;
        for source in [first, second] {
            let mut legacy = dial(address, source).await;
            assert_eq!(next_frame(&mut legacy).await["type"], "hello");
            assert_eq!(next_frame(&mut legacy).await["type"], "snapshot");
            let (at, release) =
                crate::path_gate::http::files::move_exclusive_hold::hold(ws.root(), source);
            let blocked = if source == first {
                "taken.excalidraw"
            } else {
                "other.excalidraw"
            };
            let moving = tokio::spawn(post_move(state.clone(), source, blocked));
            tokio::time::timeout(ATTACH_WINDOW, at)
                .await
                .unwrap()
                .unwrap();
            let hint = next_frame(&mut board).await;
            assert_eq!(hint["type"], "moved");
            assert_eq!(hint["done"], false);
            assert_eq!(hint["to"], blocked);
            assert_eq!(policy_close(&mut board).await.0, 1000);
            let outside = drawing(json!([label("taken", 1, 1)]));
            ws.write_text(blocked, &outside).unwrap();
            release.send(()).unwrap();
            assert_eq!(moving.await.unwrap(), StatusCode::CONFLICT);
            assert_eq!(ws.read_text(blocked).unwrap(), outside);
            assert_eq!(policy_close(&mut legacy).await.0, 1000);
            board = dial(address, &format!("{source}&move=1&client=canvas&resume=1")).await;
            assert_eq!(next_frame(&mut board).await["type"], "hello");
            let snapshot = next_frame(&mut board).await;
            assert_eq!(snapshot["type"], "snapshot");
            assert_eq!(snapshot["client"], "canvas");
            assert_eq!(snapshot["elements"][0]["id"], "stroke");
            if source == first {
                assert_eq!(snapshot["dirty"], true);
                state
                    .workspace
                    .scenes
                    .flush_pass(&ws, &state.self_writes)
                    .await;
                assert_eq!(next_frame(&mut board).await["type"], "flush");
                assert_eq!(ws.read_text(first).unwrap(), accepted);
                assert_eq!(
                    post_move(state.clone(), first, second).await,
                    StatusCode::OK
                );
                assert_eq!(next_frame(&mut board).await["type"], "moved");
                assert_eq!(policy_close(&mut board).await.0, 1000);
                board = dial(address, &format!("{second}&move=1&client=canvas&resume=1")).await;
                assert_eq!(next_frame(&mut board).await["type"], "hello");
                assert_eq!(next_frame(&mut board).await["type"], "snapshot");
            }
        }
        let (frames, close) =
            whole_exchange(address, "b.excalidraw&move=1&client=canvas&resume=1").await;
        let redirect: Value = serde_json::from_str(&frames[1]).unwrap();
        assert_eq!(redirect["type"], "moved");
        assert_eq!(redirect["done"], true);
        assert_eq!(redirect["to"], second);
        assert_eq!(close.unwrap().0, 1000);
        server.abort();
    }

    /// The types of the frames a socket hears until it is silent for 300 ms.
    async fn types_until_quiet(client: &mut Client) -> Vec<String> {
        let mut heard = Vec::new();
        while let Some(text) = text_within(client, std::time::Duration::from_millis(300)).await {
            let frame: Value = serde_json::from_str(&text).expect("server frames are JSON");
            heard.push(frame["type"].as_str().unwrap_or_default().to_string());
        }
        heard
    }

    /// A board with no move of its own pushes while another page's move
    /// holds the drawing, between the move's write and its settle: the push
    /// is refused `moving`, a reason the board dials again on, and none of
    /// it is taken. The board's dial meets the move's fence and is not
    /// answered while the move waits at its gap; let go within the dial's
    /// deadline, the move ends and the dial meets the session as the move
    /// left it. Where the rename failed (another file has
    /// the name), that is the session at the path as it was, which takes the
    /// board's element; where it went through, a removed session, which
    /// refuses it `removed`, and the moved file lacks it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawing_push_while_a_move_holds_the_file_is_refused_moving_and_the_redial_meets_the_moves_end(
    ) {
        use futures::SinkExt;
        let push = json!({
            "type": "push",
            "elements": [{"id": "typed", "type": "rectangle", "version": 1,
                          "versionNonce": 1, "index": "a1", "isDeleted": false}],
        })
        .to_string();
        let mut outcomes = Vec::new();
        for rename_fails in [true, false] {
            let (_cfg, root, state) = board_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let _fallback = chan_workspace::move_hooks::force_class(
                workspace.root(),
                None,
                chan_workspace::MoveArm::Fallback,
            );
            let (address, server) = serve(state.clone()).await;
            let mut board = dial(address, "b.excalidraw").await;
            assert_eq!(next_frame(&mut board).await["type"], "hello");
            assert_eq!(next_frame(&mut board).await["type"], "snapshot");

            let (at, release) = crate::path_gate::http::files::move_gap_hold::hold(
                workspace.root(),
                "b.excalidraw",
            );
            let moving = tokio::spawn(post_move(state.clone(), "b.excalidraw", "c.excalidraw"));
            assert!(
                matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(10), at).await,
                    Ok(Ok(()))
                ),
                "fixture: the move reaches its seam"
            );
            // A collision at preflight would leave the board free to edit.
            // Occupy the destination while the move holds the source.
            if rename_fails {
                workspace
                    .write_text(
                        "c.excalidraw",
                        r#"{"type":"excalidraw","version":2,"source":"taken","elements":[],"appState":{},"files":{}}"#,
                    )
                    .unwrap();
            }
            board
                .send(tokio_tungstenite::tungstenite::Message::text(push.clone()))
                .await
                .expect("send the push");
            let (refusal, refusal_close) = answer_to_push(&mut board).await;
            let mut redial = dial(address, "b.excalidraw").await;
            assert_eq!(next_frame(&mut redial).await["type"], "hello");
            let answered_while_held =
                text_within(&mut redial, std::time::Duration::from_millis(200)).await;
            assert!(release.send(()).is_ok(), "fixture: the move lets go");
            let moved = tokio::time::timeout(std::time::Duration::from_secs(10), moving)
                .await
                .expect("the move is answered once its seam lets go")
                .unwrap();
            let opening = types_until_quiet(&mut redial).await;
            redial
                .send(tokio_tungstenite::tungstenite::Message::text(push.clone()))
                .await
                .expect("send the push again");
            let (answer, answer_close) = answer_to_push(&mut redial).await;
            let session = state
                .workspace
                .scenes
                .get("b.excalidraw")
                .expect("the session lives");
            crate::path_gate::scene_sessions::flush_session(
                &session,
                &workspace,
                &crate::self_writes::SelfWrites::new(),
            )
            .await;
            let holds_typed = |path: &str| {
                std::fs::read_to_string(root.path().join(path))
                    .ok()
                    .map(|file| file.contains("\"typed\""))
            };
            outcomes.push((
                rename_fails,
                refusal,
                refusal_close,
                answered_while_held,
                moved,
                opening,
                answer["type"].as_str().map(str::to_string),
                answer["reason"].as_str().map(str::to_string),
                answer_close,
                holds_typed("b.excalidraw"),
                holds_typed("c.excalidraw"),
            ));
            server.abort();
        }
        let refusal = json!({
            "type": "error",
            "message": "the file is being moved; the edit was not applied and is sent again later",
            "reason": "moving",
        });
        let moving_close = Some((1008, "moving".to_string()));
        let owned = |types: &[&str]| types.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        assert_eq!(
            outcomes,
            [
                (
                    true,
                    refusal.clone(),
                    moving_close.clone(),
                    None,
                    axum::http::StatusCode::CONFLICT,
                    owned(&["snapshot"]),
                    Some("push-ok".to_string()),
                    None,
                    None,
                    Some(true),
                    Some(false),
                ),
                (
                    false,
                    refusal,
                    moving_close,
                    None,
                    axum::http::StatusCode::OK,
                    owned(&["snapshot", "removed"]),
                    Some("error".to_string()),
                    Some("removed".to_string()),
                    Some((1008, "removed".to_string())),
                    None,
                    Some(false),
                ),
            ],
            "(the rename fails, the answer to the push during the move, its close, a frame \
             the redial heard while the move held, the move, the redial's opening, the answer \
             to its push, its reason, its close, whether b.excalidraw and c.excalidraw hold \
             the element after a flush)"
        );
    }

    /// Both dials meet a move whose renames hold the tenant's tree
    /// exclusive, on real sockets and the real clock. The move waits under
    /// its exclusive lease, the destination's name taken in its gap by
    /// another file: the board's push is refused `moving` at once, while a
    /// redial of the moving drawing and a dial of another drawing each hear
    /// their hello, then a `path-busy` error, then a 1008 close naming it, at
    /// the admission's deadline. Let go, the move answers 409, and a redial of
    /// each drawing attaches, the moving drawing's taking the board's push.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drawing_dials_while_a_moves_renames_hold_the_tree_hear_path_busy_and_attach_once_it_ends(
    ) {
        use futures::SinkExt;
        let ten = std::time::Duration::from_secs(10);
        let board_text = r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#;
        let push = json!({
            "type": "push",
            "elements": [{"id": "typed", "type": "rectangle", "version": 1,
                          "versionNonce": 1, "index": "a1", "isDeleted": false}],
        })
        .to_string();
        let (_cfg, root, state) = board_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let _fallback = chan_workspace::move_hooks::force_class(
            workspace.root(),
            None,
            chan_workspace::MoveArm::Fallback,
        );
        workspace
            .write_text("other.excalidraw", board_text)
            .unwrap();
        let (address, server) = serve(state.clone()).await;
        let mut board = dial(address, "b.excalidraw").await;
        assert_eq!(next_frame(&mut board).await["type"], "hello");
        assert_eq!(next_frame(&mut board).await["type"], "snapshot");
        let (at_gap, gap) =
            crate::path_gate::http::files::move_gap_hold::hold(workspace.root(), "b.excalidraw");
        let (at_exclusive, exclusive) = crate::path_gate::http::files::move_exclusive_hold::hold(
            workspace.root(),
            "b.excalidraw",
        );
        let moving = tokio::spawn(post_move(state.clone(), "b.excalidraw", "c.excalidraw"));
        assert!(
            matches!(tokio::time::timeout(ten, at_gap).await, Ok(Ok(()))),
            "fixture: the move reaches its gap"
        );
        workspace.write_text("c.excalidraw", board_text).unwrap();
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
            && state.workspace.gate.test_users("b.excalidraw") == 1;
        let pushed = std::time::Instant::now();
        board
            .send(tokio_tungstenite::tungstenite::Message::text(push.clone()))
            .await
            .expect("send the push");
        let (refusal, refusal_close) = answer_to_push(&mut board).await;
        let refused_at_once = pushed.elapsed() < crate::path_gate::ADMISSION_WAIT;
        let dialed = std::time::Instant::now();
        let (redial, unrelated) = tokio::join!(
            whole_exchange(address, "b.excalidraw"),
            whole_exchange(address, "other.excalidraw")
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
        let mut again = dial(address, "b.excalidraw").await;
        let again_opening = (
            next_frame(&mut again).await["type"].clone(),
            next_frame(&mut again).await["type"].clone(),
        );
        again
            .send(tokio_tungstenite::tungstenite::Message::text(push))
            .await
            .expect("send the push again");
        let (answer, _) = answer_to_push(&mut again).await;
        let mut other = dial(address, "other.excalidraw").await;
        let other_opening = (
            next_frame(&mut other).await["type"].clone(),
            next_frame(&mut other).await["type"].clone(),
        );
        server.abort();
        let frames = |texts: Vec<String>| {
            texts
                .iter()
                .map(|text| serde_json::from_str::<Value>(text).expect("server frames are JSON"))
                .collect::<Vec<_>>()
        };
        let busy = (
            vec![
                serde_json::from_str::<Value>(HELLO).unwrap(),
                json!({"type": "error", "reason": "path-busy", "message": "path busy"}),
            ],
            Some((1008, "path-busy".to_string())),
        );
        let opened = (json!("hello"), json!("snapshot"));
        assert_eq!(
            (
                tree_exclusive,
                (refusal["reason"].clone(), refusal_close, refused_at_once),
                (frames(redial.0), redial.1),
                (frames(unrelated.0), unrelated.1),
                dials_waited,
                moved,
                (again_opening, answer["type"].clone()),
                other_opening,
                std::fs::read_to_string(root.path().join("c.excalidraw")).ok(),
            ),
            (
                true,
                (json!("moving"), Some((1008, "moving".to_string())), true),
                busy.clone(),
                busy,
                true,
                axum::http::StatusCode::CONFLICT,
                (opened.clone(), json!("push-ok")),
                opened,
                Some(board_text.to_owned()),
            ),
            "(the tree exclusive at the move's lease, (the push's refusal, its close, at once), \
             (the redial of b.excalidraw's frames, its close), (the dial of other.excalidraw's \
             frames, its close), the dials waited the admission's deadline, the move, (the \
             opening of a redial of b.excalidraw, the answer to the board's push there), the \
             opening of a dial of other.excalidraw, c.excalidraw)"
        );
    }

    // ---- a reload of a conflict, over a real route --------------------------

    /// The frames a socket hears until it is silent for 300 ms.
    async fn frames_until_quiet(client: &mut Client) -> Vec<Value> {
        let mut heard = Vec::new();
        while let Some(text) = text_within(client, std::time::Duration::from_millis(300)).await {
            heard.push(serde_json::from_str(&text).expect("server frames are JSON"));
        }
        heard
    }

    /// What a drawing page reads of its session from the frames it hears
    /// after its opening `snapshot`, folded as the page folds them: whether
    /// the server holds a scene its file lacks, and the file time the page
    /// keeps as its token. A `push-ok` that changed the scene and an `update`
    /// leave the server dirty until a `flush` or a `snapshot` says otherwise;
    /// a `flush` names the file's time where it has one, a `snapshot` always.
    fn page_read(opening: &Value, heard: &[Value]) -> (bool, Option<String>) {
        let token = |frame: &Value| frame["mtime_ns"].as_str().map(str::to_string);
        let mut read = (opening["dirty"] == true, token(opening));
        for frame in heard {
            match frame["type"].as_str() {
                Some("push-ok") if frame["changed"] == true => read.0 = true,
                Some("update") => read.0 = true,
                Some("flush") if frame.get("error").is_some() => read.0 |= frame["dirty"] == true,
                Some("flush") => {
                    read.0 = frame["dirty"] == true;
                    if frame.get("mtime_ns").is_some() {
                        read.1 = token(frame);
                    }
                }
                Some("snapshot") => read = (frame["dirty"] == true, token(frame)),
                _ => {}
            }
        }
        read
    }

    /// One of two pages attached to a drawing holds an edit the file lacks
    /// when another program writes the file, and the session holds the
    /// conflict. That page reloads from disk, which changes the scene: every
    /// page, the one that asked included, hears the disk's scene in an
    /// `update` and then a `flush` that says the session is clean at the
    /// file's time, so each reads the board as written, with nothing
    /// unwritten on the server and the file's time as its token, as a
    /// document's reload leaves its pages. The file keeps what the other
    /// program wrote.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drawings_reload_that_changes_the_scene_leaves_every_page_reading_it_as_written() {
        use futures::SinkExt;
        use tower::ServiceExt;
        let (_cfg, root, state) = board_state();
        let workspace = state.workspace.test_workspace().unwrap();
        let (address, server) = serve(state.clone()).await;
        let mut pages = Vec::new();
        for window in ["win-1", "win-2"] {
            let mut page = dial_query(address, &format!("path=b.excalidraw&w={window}")).await;
            assert_eq!(next_frame(&mut page).await["type"], "hello");
            let opening = next_frame(&mut page).await;
            assert_eq!(opening["type"], "snapshot", "{opening}");
            pages.push((page, opening, Vec::new()));
        }

        // The page that asks has an edit the file lacks.
        let push = json!({
            "type": "push",
            "elements": [{"id": "mine", "type": "rectangle", "version": 1,
                          "versionNonce": 1, "index": "a1", "isDeleted": false}],
        })
        .to_string();
        pages[0]
            .0
            .send(tokio_tungstenite::tungstenite::Message::text(push))
            .await
            .expect("send the push");
        for (page, _, heard) in &mut pages {
            heard.extend(frames_until_quiet(page).await);
        }
        let pushed = pages[0].2.first().cloned().unwrap_or_default();
        assert_eq!(pushed["type"], "push-ok", "fixture: the edit is taken");
        let shown_version = pushed["version"].as_u64().expect("a version");

        // Another program writes the file meanwhile, at a time no write of the
        // test had, and the session holds the conflict.
        let disk = json!({
            "type": "excalidraw",
            "version": 2,
            "source": "another program",
            "elements": [{"id": "theirs", "type": "rectangle", "version": 1,
                          "versionNonce": 2, "index": "a2", "isDeleted": false}],
            "appState": {},
            "files": {},
        })
        .to_string();
        workspace.write_text("b.excalidraw", &disk).unwrap();
        let file_time = 1_700_000_000_000_000_123_i64;
        std::fs::File::options()
            .write(true)
            .open(root.path().join("b.excalidraw"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123))
            .unwrap();
        let stat = workspace.stat("b.excalidraw").unwrap();
        assert_eq!(stat.mtime_ns, Some(file_time), "fixture: the file's time");
        let session = state
            .workspace
            .scenes
            .get("b.excalidraw")
            .expect("the session lives");
        session.test_force_conflict(disk.clone(), &stat);
        assert!(
            pages
                .iter()
                .all(|(_, opening, heard)| page_read(opening, heard).0),
            "fixture: every page reads the server dirty before the reload"
        );

        let body = json!({
            "path": "b.excalidraw",
            "action": "reload",
            "authority_version": shown_version,
        })
        .to_string();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::router(state.clone()).oneshot(
                axum::http::Request::post("/api/session-conflicts/resolve")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            ),
        )
        .await
        .expect("the reload is answered within the deadline")
        .unwrap();
        let status = answer.status();
        let answer: Value = serde_json::from_slice(
            &axum::body::to_bytes(answer.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .expect("the answer is JSON");

        let file_token = Some(file_time.to_string());
        let mut outcomes = Vec::new();
        for (mut page, opening, mut heard) in pages {
            let after = frames_until_quiet(&mut page).await;
            let types: Vec<String> = after
                .iter()
                .map(|frame| frame["type"].as_str().unwrap_or_default().to_string())
                .collect();
            let update_has_theirs = after.first().is_some_and(|frame| {
                frame["type"] == "update"
                    && frame["elements"]
                        .as_array()
                        .is_some_and(|all| all.iter().any(|e| e["id"] == "theirs"))
            });
            let flush = after.iter().find(|frame| frame["type"] == "flush").cloned();
            heard.extend(after);
            outcomes.push((types, update_has_theirs, flush, page_read(&opening, &heard)));
        }
        server.abort();
        let flush = json!({
            "type": "flush",
            "dirty": false,
            "mtime_ns": file_time.to_string(),
            "size": disk.len(),
        });
        let every_page = (
            vec!["update".to_string(), "flush".to_string()],
            true,
            Some(flush),
            (false, file_token.clone()),
        );
        assert_eq!(
            (
                status,
                answer["disk_conflicted"].clone(),
                answer["mtime_ns"].clone(),
                outcomes,
                std::fs::read_to_string(root.path().join("b.excalidraw")).unwrap() == disk,
            ),
            (
                axum::http::StatusCode::OK,
                json!(false),
                json!(file_time.to_string()),
                vec![every_page.clone(), every_page],
                true,
            ),
            "(the reload's status, its answer's disk_conflicted and mtime_ns, then for the \
             page that asked and the other: the frames it heard after the reload, whether \
             the first is an update with the disk's element, its flush frame (naming the \
             file's time and size), and what it \
             reads (the server dirty, its file token); whether the file holds what the other \
             program wrote)"
        );
    }

    // ---- a dial that names a file root ------------------------------------

    /// The path a draft drawing's primary file has in its own root. A user
    /// file can have the same spelling in the workspace root.
    const DRAFT_SPELLING: &str = "untitled-1/untitled-1.excalidraw";

    /// What the error frame says to a dial that names another root.
    const WORKSPACE_FILES_ONLY: &str = "scene sessions serve workspace files only: \
         a draft is read and written through /api/fs with root=draft";

    /// A tenant's state over one workspace that holds, when `user_board` is
    /// set, an empty board in a user file at [`DRAFT_SPELLING`].
    fn draft_spelling_state(user_board: bool) -> (TempDir, TempDir, Arc<AppState>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        if user_board {
            std::fs::create_dir_all(root.path().join("untitled-1")).unwrap();
            workspace
                .write_text(
                    DRAFT_SPELLING,
                    r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
                )
                .unwrap();
        }
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        (cfg, root, state)
    }

    async fn dial_query(address: std::net::SocketAddr, query: &str) -> Client {
        let (client, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/api/scene/ws?{query}"))
                .await
                .expect("dial the scene route");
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
        let second = next_frame(&mut client).await;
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

    /// A draft drawing's path can spell a user file's. A dial that names
    /// the draft root is not attached to that user file: it is refused, no
    /// session is made for the path, and the file is as it was.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_beside_a_user_file_of_its_spelling() {
        let (_cfg, root, state) = draft_spelling_state(true);
        let before = std::fs::read(root.path().join(DRAFT_SPELLING)).unwrap();
        let (address, server) = serve(state.clone()).await;
        assert_root_refusal(
            address,
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        assert!(
            state.workspace.scenes.get(DRAFT_SPELLING).is_none(),
            "the refused dial left a session on the user file"
        );
        assert_eq!(
            std::fs::read(root.path().join(DRAFT_SPELLING)).unwrap(),
            before
        );
        server.abort();
    }

    /// Every shape that names another root is refused alike: the draft root
    /// with no id, an id with no root, and the transfer-only root.
    #[tokio::test]
    async fn a_draft_id_alone_and_the_filesystem_root_are_refused_as_the_draft_root_is() {
        let (_cfg, _root, state) = draft_spelling_state(true);
        let (address, server) = serve(state.clone()).await;
        for tag in ["root=draft", "draft_id=d1", "root=filesystem"] {
            assert_root_refusal(
                address,
                &format!("path=untitled-1/untitled-1.excalidraw&w=win-1&{tag}"),
            )
            .await;
            assert!(
                state.workspace.scenes.get(DRAFT_SPELLING).is_none(),
                "`{tag}`: the refused dial left a session on the user file"
            );
        }
        server.abort();
    }

    /// The refusal is of the root, not of a missing file: where no user file
    /// has the draft's spelling the dial hears the same sentence.
    #[tokio::test]
    async fn a_dial_naming_the_draft_root_is_refused_where_no_user_file_has_its_spelling() {
        let (_cfg, _root, state) = draft_spelling_state(false);
        let (address, server) = serve(state).await;
        assert_root_refusal(
            address,
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=draft&draft_id=d1",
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
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=draft&draft_id=d1",
        )
        .await;
        server.abort();
    }

    /// A root the server does not know is a request error: the handshake is
    /// refused before any upgrade.
    #[tokio::test]
    async fn a_dial_naming_an_unknown_root_fails_the_handshake() {
        let (_cfg, _root, state) = draft_spelling_state(true);
        let (address, server) = serve(state).await;
        let dial = tokio_tungstenite::connect_async(format!(
            "ws://{address}/api/scene/ws?path=untitled-1/untitled-1.excalidraw&w=win-1&root=elsewhere"
        ))
        .await;
        match dial {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status().as_u16(), 400);
            }
            Ok(_) => panic!("a dial naming an unknown root upgraded"),
            Err(other) => panic!("expected the handshake refused with a status, got {other:?}"),
        }
        server.abort();
    }

    /// Naming the workspace root is the untagged dial said aloud.
    #[tokio::test]
    async fn a_dial_naming_the_workspace_root_attaches_as_an_untagged_one() {
        let (_cfg, _root, state) = draft_spelling_state(true);
        let (address, server) = serve(state).await;
        let mut client = dial_query(
            address,
            "path=untitled-1/untitled-1.excalidraw&w=win-1&root=workspace",
        )
        .await;
        let hello = next_frame(&mut client).await;
        assert_eq!(hello["type"], "hello", "{hello}");
        let second = next_frame(&mut client).await;
        assert_eq!(second["type"], "snapshot", "{second}");
        server.abort();
    }

    // ---- two scripted clients over the attach-handle surface ------------

    fn fixture(files: &[(&str, &str)]) -> (TempDir, TempDir, Arc<chan_workspace::Workspace>) {
        let cfg = TempDir::new().expect("temp config");
        let root = TempDir::new().expect("temp workspace");
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for (path, content) in files {
            workspace.write_text(path, content).unwrap();
        }
        (cfg, root, workspace)
    }

    #[tokio::test]
    async fn two_clients_converge_and_lww_losers_stay_silent() {
        let (_cfg, _root, workspace) = fixture(&[(
            "b.excalidraw",
            r#"{"type":"excalidraw","version":2,"source":"t","elements":[],"appState":{},"files":{}}"#,
        )]);
        let registry = Arc::new(SceneRegistry::new());
        let mut a = registry
            .attach(&workspace, "b.excalidraw", "win-a")
            .await
            .unwrap();
        let mut b = registry
            .attach(&workspace, "b.excalidraw", "win-b")
            .await
            .unwrap();
        let mut rxa = a.take_frames();
        let mut rxb = b.take_frames();
        // Both start from the snapshot.
        assert!(rxa.try_recv().unwrap().contains("\"snapshot\""));
        assert!(rxb.try_recv().unwrap().contains("\"snapshot\""));

        // A draws; B hears the update; A only gets the ack.
        a.push(
            vec![json!({"id":"r1","version":1,"versionNonce":10,"index":"a1"})],
            None,
            None,
        )
        .unwrap();
        assert!(rxa.try_recv().unwrap().contains("push-ok"));
        assert!(rxa.try_recv().is_err(), "no own echo");
        let update: serde_json::Value = serde_json::from_str(&rxb.try_recv().unwrap()).unwrap();
        assert_eq!(update["type"], "update");
        assert_eq!(update["elements"][0]["id"], "r1");

        // B answers with a concurrent lower-versioned edit of the same
        // element: the authority discards it, acks B, fans nothing.
        b.push(
            vec![json!({"id":"r1","version":1,"versionNonce":11,"index":"a1"})],
            None,
            None,
        )
        .unwrap();
        assert!(rxb.try_recv().unwrap().contains("push-ok"));
        assert!(rxa.try_recv().is_err(), "loser never fans");

        // B catches up through its own next win.
        b.push(
            vec![json!({"id":"r1","version":2,"versionNonce":3,"index":"a1","angle":45})],
            None,
            None,
        )
        .unwrap();
        let a_update: serde_json::Value = serde_json::from_str(&rxa.try_recv().unwrap()).unwrap();
        assert_eq!(a_update["elements"][0]["angle"], 45);

        let (text_a, _) = a.session().authority_view();
        let (text_b, _) = b.session().authority_view();
        assert_eq!(text_a, text_b, "one authority");
        assert!(text_a.contains("\"angle\": 45"));
    }

    /// The drawing socket's row, a row of one typed operation, through the
    /// tenant's own router over a real workspace: what a dial admits at the
    /// gate, and what an admit another tenant minted is answered. No
    /// flusher, reconciler or reaper runs on these tenants, so a tenant's
    /// admission log holds what its requests admitted and nothing else.
    mod typed_ops {
        use super::*;

        use crate::path_gate::endpoint::GetSceneWs;
        use crate::path_gate::http::Assembly;
        use crate::path_gate::scene_sessions::SceneSession;
        use crate::path_gate::session::doc::tests::typed_ops::ExpectedAttachment;
        use crate::path_gate::witness::{AdmissionRecord, Spawner};
        use crate::path_gate::Op;
        use crate::route_authority::{OpId, TenantTable};

        /// The board of [`board_state`].
        const BOARD: &str = "b.excalidraw";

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

        /// Whether `session` comes to hold no attachment within ten seconds:
        /// a socket's detach tells nobody.
        async fn detached(session: &SceneSession) -> bool {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while session.attach_count() != 0 {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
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

        /// A dial of the board, past its hello and its opening snapshot.
        async fn attach_board(address: std::net::SocketAddr) -> Client {
            let mut client = dial(address, BOARD).await;
            let hello = next_frame(&mut client).await;
            assert_eq!(hello["type"], "hello", "{hello}");
            let snapshot = next_frame(&mut client).await;
            assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
            client
        }

        fn draw(version: u64) -> Value {
            json!({
                "type": "push",
                "elements": [{
                    "id": "r1", "type": "rectangle", "index": "a1",
                    "version": version, "versionNonce": version, "x": version
                }]
            })
        }

        #[tokio::test]
        async fn a_drawing_socket_records_each_accepted_push_and_its_detach_under_its_dial() {
            let (_cfg, _root, state) = board_state();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let mut client = attach_board(address).await;
            let dial = ExpectedAttachment::dial(&state, BOARD, "/api/scene/ws", OpId::SceneSocket);
            let session = state.workspace.scenes.get(BOARD).expect("board");
            for version in [1, 2] {
                send_frame(&mut client, &draw(version)).await;
                expect_ack(&mut client, version).await;
            }
            let accepted = session.authority_view().0;
            let board: Value = serde_json::from_str(&accepted).unwrap();
            assert_eq!(board["elements"][0]["x"], 2);
            state.workspace.gate.test_advance_generation();
            send_frame(&mut client, &draw(3)).await;
            let (answer, close) = answer_to_push(&mut client).await;
            assert_eq!(answer["type"], "error");
            assert_eq!(answer["reason"], "resetting");
            assert_eq!(close, Some((1008, "resetting".into())));
            assert!(detached(&session).await);
            assert_eq!(session.authority_view().0, accepted);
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
        async fn a_dirty_drawing_detach_is_settled_by_one_flusher_pass() {
            let (_cfg, _root, state) = board_state();
            let workspace = state.workspace.test_workspace().unwrap();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let mut client = attach_board(address).await;
            let dial = ExpectedAttachment::dial(&state, BOARD, "/api/scene/ws", OpId::SceneSocket);
            let session = state.workspace.scenes.get(BOARD).expect("board");
            send_frame(&mut client, &draw(1)).await;
            expect_ack(&mut client, 1).await;
            let accepted = session.authority_view().0;
            assert_eq!(session.test_flush_state(), (true, false));
            assert_ne!(workspace.read_text(BOARD).unwrap(), accepted);
            client.close(None).await.expect("close the socket");
            assert!(detached(&session).await);
            state
                .workspace
                .scenes
                .flush_pass(&workspace, &state.self_writes)
                .await;
            let entries = state.workspace.gate.test_witness().timeline();
            assert_eq!(
                entries[..3],
                [dial.admit(Op::Attach), dial.push(1), dial.detach(true)]
            );
            dial.assert_pass(&entries[3..], Spawner::SceneFlusher, true, Some(1));
            assert_eq!(workspace.read_text(BOARD).unwrap(), accepted);
            assert_eq!(session.test_flush_state(), (false, false));
            server.abort();
        }

        /// A dial of the board through the tenant's own router, served on a
        /// loopback port, hears its hello and its snapshot and admits once:
        /// an attach over the board's own key, in the generation the gate
        /// was in. Closing the socket ends its attachment and admits
        /// nothing.
        #[tokio::test]
        async fn a_drawing_socket_dialled_through_the_tenants_router_attaches_once() {
            let (_cfg, _root, state) = board_state();
            let generation = state.workspace.gate.test_generation();
            let (address, server) = serve_app(crate::router(Arc::clone(&state))).await;
            let mut client = attach_board(address).await;
            let session = state
                .workspace
                .scenes
                .get(BOARD)
                .expect("the dial loads the board");
            assert_eq!(session.attach_count(), 1, "the socket holds its attachment");
            let attached = [admission(Op::Attach, BOARD, generation)];
            assert_eq!(admissions(&state), attached);
            client.close(None).await.expect("close the socket");
            assert!(
                detached(&session).await,
                "the socket's close ends its attachment"
            );
            assert_eq!(admissions(&state), attached, "a detach admits nothing");
            server.abort();
        }

        /// What each operation a route of [`serve_socket_admits`] ran
        /// answered: its status and, for a refusal, its body.
        type Answers = tokio::sync::mpsc::UnboundedReceiver<(StatusCode, Vec<u8>)>;

        /// Serve, on a loopback port, a route registered at the drawing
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
            let (answered, answers) = tokio::sync::mpsc::unbounded_channel();
            let running = Arc::clone(running);
            let hand_over = move |row: Row<GetSceneWs>,
                                  Query(query): Query<SceneQuery>,
                                  ws: WebSocketUpgrade| {
                let running = Arc::clone(&running);
                let answered = answered.clone();
                async move {
                    let response = running
                        .workspace
                        .op_scene_socket(&running, row.admit((query, ws)));
                    let status = response.status();
                    if status == StatusCode::SWITCHING_PROTOCOLS {
                        let _ = answered.send((status, Vec::new()));
                        return response;
                    }
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .expect("body")
                        .to_vec();
                    let _ = answered.send((status, body.clone()));
                    (status, body).into_response()
                }
            };
            let mut assembly = Assembly::new(&minting.workspace, TenantTable::Workspace);
            let app = assembly
                .get("/api/scene/ws", hand_over)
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
        async fn a_drawing_socket_admit_minted_by_another_tenant_is_refused() {
            let (_cfg, _root, ours) = board_state();
            let (_their_cfg, _their_root, theirs) = board_state();
            let generation = ours.workspace.gate.test_generation();
            assert_eq!(generation, theirs.workspace.gate.test_generation());
            let (address, server, mut answers) = serve_socket_admits(&theirs, &ours).await;
            let dial = tokio_tungstenite::connect_async(format!(
                "ws://{address}/api/scene/ws?path={BOARD}&w=win-1"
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
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).expect("a JSON answer"),
                json!({"error": "operation identity mismatch"})
            );
            assert!(ours.workspace.scenes.get(BOARD).is_none());
            assert!(theirs.workspace.scenes.get(BOARD).is_none());
            assert_eq!(admissions(&ours), []);
            assert_eq!(admissions(&theirs), []);
            server.abort();

            let (address, server, mut answers) = serve_socket_admits(&ours, &ours).await;
            let _client = attach_board(address).await;
            let (status, _) = answers.recv().await.expect("the operation answered");
            assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                admissions(&ours),
                [admission(Op::Attach, BOARD, generation)]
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
            use futures::StreamExt;
            let (_cfg, _root, state) = board_state();
            let generation = state.workspace.gate.test_generation();
            let running = Arc::clone(&state);
            let advanced = move |row: Row<GetSceneWs>,
                                 Query(query): Query<SceneQuery>,
                                 ws: WebSocketUpgrade| {
                let running = Arc::clone(&running);
                async move {
                    running.workspace.gate.test_advance_generation();
                    running
                        .workspace
                        .op_scene_socket(&running, row.admit((query, ws)))
                }
            };
            let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
            let app = assembly
                .get("/api/scene/ws", advanced)
                .with_state(Arc::clone(&state));
            let (address, server) = serve_app(app).await;
            let mut client = dial(address, BOARD).await;
            let hello = next_frame(&mut client).await;
            let error = next_frame(&mut client).await;
            assert_eq!(
                (hello, error),
                (
                    json!({"type": "hello"}),
                    json!({"type": "error", "reason": "path-busy", "message": "path busy"})
                ),
                "(the hello, the frame after it)"
            );
            let close = tokio::time::timeout(std::time::Duration::from_secs(30), client.next())
                .await
                .expect("a close within the deadline");
            let Some(Ok(tokio_tungstenite::tungstenite::Message::Close(Some(frame)))) = close
            else {
                panic!("expected a policy close, got {close:?}");
            };
            assert_eq!(
                (u16::from(frame.code), frame.reason.as_str()),
                (1008, "path-busy")
            );
            assert_eq!(
                state.workspace.gate.test_generation(),
                generation + 1,
                "the handler began one generation"
            );
            assert!(
                state.workspace.scenes.get(BOARD).is_none(),
                "nothing attached"
            );
            assert_eq!(admissions(&state), [], "the attach was not admitted");
            server.abort();
        }
    }
}

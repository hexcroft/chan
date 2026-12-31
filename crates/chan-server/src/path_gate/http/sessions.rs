//! A window's layout blob in its tenant's workspace: the resolvers of the
//! two endpoints both tenants mount, and the typed operations a workspace
//! tenant's requests run.
//!
//! `PUT` and `DELETE /api/session` are one handler each on both tenants. A
//! workspace tenant's row runs a typed operation and holds a ticket; a
//! terminal tenant's keeps the blob in stores of its own and holds none. The
//! resolvers take the row by its tenant ([`Row::by_tenant`]), so the handler
//! is handed the operation's admit or its input back.
//!
//! The operations admit no path: a layout blob is client state, kept beside
//! the workspace's content and never in its tree. They also run effects
//! that are not the workspace's, on the window the blob belongs to: a write
//! marks the window persisted, and a delete unpersists it and may reap its
//! terminal sessions. And a request that finds no live workspace still has
//! a store to fall back on, which must go on answering while a reset or an
//! import holds the cell with the gate closed. So these operations judge
//! the gate in two parts, both ahead of every effect: that the admit's
//! generation is the gate's present one, whatever the cell holds, and that
//! the gate is open, only beside a live cell.
//!
//! A window close of the control socket deletes a layout too: the one a
//! window that is gone left behind. That delete is a second entry of the
//! delete's operation ([`TenantWorkspace::op_session_delete_for_control`]),
//! for an admit the socket's dispatch minted. It runs no effect on a window
//! and has no store to fall back on, so it asks for an open gate before it
//! looks at the cell. Each entry refuses an admit the other's source
//! minted.

use std::sync::Arc;

use axum::body::Bytes;
use axum::response::{IntoResponse, Response};
use chan_workspace::{ChanError, Workspace};

#[cfg(test)]
use super::super::op::TypedOp;
use super::super::op::{Admit, Admitted, OpRefused, SessionDelete, SessionPut};
#[cfg(test)]
use super::super::witness::{Effect, EffectRecord, Step};
use super::super::TenantWorkspace;
use super::endpoint::{DeleteSession, PutSession};
use super::row::resolver::Resolver;
pub(crate) use super::row::ByTenant;
use super::Row;
use crate::routes::sessions::{
    broadcast_session_changed, persist_window, release_window, SessionQuery,
};
use crate::routes::{run_blocking, BlockingTaskFailed};
use crate::state::AppState;

impl Resolver for PutSession {
    type Input = (SessionQuery, Bytes);
    type Arms = ByTenant<SessionPut>;

    /// Nothing of the request picks the arm: the tenant whose router the
    /// request came through does, and the row says which.
    async fn resolve(row: Row<Self>, input: Self::Input) -> Self::Arms {
        row.by_tenant(input)
    }
}

impl Resolver for DeleteSession {
    type Input = SessionQuery;
    type Arms = ByTenant<SessionDelete>;

    /// Nothing of the request picks the arm: the tenant whose router the
    /// request came through does, and the row says which.
    async fn resolve(row: Row<Self>, input: Self::Input) -> Self::Arms {
        row.by_tenant(input)
    }
}

/// How a session operation ended on its tenant's workspace.
pub(crate) enum SessionEnd<I> {
    /// The window's effects ran, and the blob was written to the
    /// workspace's store or deleted from it.
    Done,
    /// The cell is held, empty or being filled again, in the generation
    /// the admit was minted in: the window's effects ran, nothing of the
    /// workspace was touched, and the blob is the caller's to keep in a
    /// store outside the workspace. The operation's input, handed back.
    NotLive(I),
}

/// Why a session operation did not end well.
#[derive(Debug)]
pub(crate) enum SessionRefused {
    /// Refused, with no effect on the window and nothing written.
    Op(OpRefused),
    /// The workspace's store failed, after the window's effects ran.
    Failed(ChanError),
    /// The job that works on the store did not return, after the window's
    /// effects ran.
    Unreturned(BlockingTaskFailed),
}

impl From<OpRefused> for SessionRefused {
    fn from(refused: OpRefused) -> Self {
        Self::Op(refused)
    }
}

impl From<ChanError> for SessionRefused {
    fn from(error: ChanError) -> Self {
        Self::Failed(error)
    }
}

impl IntoResponse for SessionRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Op(refused) => refused.into_response(),
            Self::Failed(error) => crate::error::err_from(&error),
            Self::Unreturned(failed) => failed.into_response(),
        }
    }
}

/// How a window close's delete of the layout its window left behind ended
/// ([`TenantWorkspace::op_session_delete_for_control`]).
#[derive(Debug)]
pub(in crate::path_gate) enum StaleLayout {
    /// The store held the window's blob, and it is deleted.
    Deleted,
    /// The store holds no blob by the window's key.
    Absent,
}

impl TenantWorkspace {
    /// Store the blob the request carries as its window's layout, in the
    /// workspace's session store, and mark the window persisted.
    ///
    /// In order: the admit is checked; the gate and the cell are judged
    /// ([`Self::session_cell_in`]); the window is marked; and, where the
    /// cell is live, the blob is written and the change announced on the
    /// tenant's bus, both inside one job of the blocking pool, so a request
    /// dropped meanwhile loses neither.
    ///
    /// Refused with the window unmarked and nothing written: an admit that
    /// is not this tenant's own for this operation, and a gate that has
    /// left the generation the admit was minted in, or that is closed
    /// beside a live cell. Where the cell is held, empty or being filled
    /// again in the admit's own generation the window is marked and the
    /// input handed back ([`SessionEnd::NotLive`]). A write the store
    /// fails is answered after the window is marked.
    pub(crate) async fn op_session_put(
        &self,
        state: &Arc<AppState>,
        admit: Admit<SessionPut>,
    ) -> Result<SessionEnd<(SessionQuery, Bytes)>, SessionRefused> {
        let admitted = admit.verify_on(self, state)?;
        let expected = admitted.expected;
        #[cfg(test)]
        let nonce = admitted.source.nonce();
        let (query, body) = admitted.input;
        let live = self.session_cell_in(expected)?;
        persist_window(state, &query);
        let Some(workspace) = live else {
            return Ok(SessionEnd::NotLive((query, body)));
        };
        let SessionQuery { w: key, client, .. } = query;
        // The job outlives this call's borrows.
        let state = Arc::clone(state);
        #[cfg(test)]
        let gate = Arc::clone(&self.gate);
        let written = run_blocking("put session", move || -> Result<(), ChanError> {
            workspace.put_session(&key, &body)?;
            #[cfg(test)]
            gate.test_witness().effect(EffectRecord {
                nonce,
                generation: expected,
                effect: Effect::Session {
                    op: SessionPut::ID,
                    key: key.clone(),
                },
            });
            #[cfg(test)]
            crate::routes::sessions::pause_after_write(&key);
            broadcast_session_changed(&state, &key, client.as_deref(), false);
            Ok(())
        })
        .await
        .map_err(SessionRefused::Unreturned)?;
        written?;
        Ok(SessionEnd::Done)
    }

    /// Delete the layout blob of the request's window from the workspace's
    /// session store, and release the window: unpersisted, and, unless the
    /// request says its terminal moved to another window, with its terminal
    /// sessions reaped.
    ///
    /// In order: the admit is checked; the gate and the cell are judged
    /// ([`Self::session_cell_in`]); the window is released; and, where the
    /// cell is live, the blob is deleted and the change announced on the
    /// tenant's bus, both inside one job of the blocking pool, so a request
    /// dropped meanwhile loses neither.
    ///
    /// Refused with the window untouched and nothing deleted: an admit that
    /// is not this tenant's own for this operation, or that no route's mint
    /// made, the control socket's delete having an entry of its own
    /// ([`Self::op_session_delete_for_control`]); and a gate that has left
    /// the generation the admit was minted in, or that is closed beside a
    /// live cell. Where the cell is held, empty or being filled again in
    /// the admit's own generation the window is released and the input
    /// handed back ([`SessionEnd::NotLive`]). A delete the store fails is
    /// answered after the window is released.
    pub(crate) async fn op_session_delete(
        &self,
        state: &Arc<AppState>,
        admit: Admit<SessionDelete>,
    ) -> Result<SessionEnd<SessionQuery>, SessionRefused> {
        let admitted = admit.verify_on(self, state)?;
        let admitted = Admitted::from_http(admitted)?;
        let expected = admitted.expected;
        #[cfg(test)]
        let nonce = admitted.source.nonce();
        let query = admitted.input;
        let live = self.session_cell_in(expected)?;
        release_window(state, &query);
        let Some(workspace) = live else {
            return Ok(SessionEnd::NotLive(query));
        };
        let SessionQuery { w: key, client, .. } = query;
        // The job outlives this call's borrows.
        let state = Arc::clone(state);
        #[cfg(test)]
        let gate = Arc::clone(&self.gate);
        let deleted = run_blocking("delete session", move || -> Result<(), ChanError> {
            workspace.delete_session(&key)?;
            #[cfg(test)]
            gate.test_witness().effect(EffectRecord {
                nonce,
                generation: expected,
                effect: Effect::Session {
                    op: SessionDelete::ID,
                    key: key.clone(),
                },
            });
            #[cfg(test)]
            crate::routes::sessions::pause_after_write(&key);
            broadcast_session_changed(&state, &key, client.as_deref(), true);
            Ok(())
        })
        .await
        .map_err(SessionRefused::Unreturned)?;
        deleted?;
        Ok(SessionEnd::Done)
    }

    /// Delete the layout blob of the admit's window from the workspace's
    /// session store, where the store holds one: what a window close of the
    /// control socket does for a window that is gone and left its layout
    /// behind. It is the delete's entry for an admit the socket's dispatch
    /// minted, as [`Self::op_session_delete`] is its entry for a route's.
    ///
    /// It touches no window: none is unpersisted and no terminal session is
    /// reaped, nothing is kept in or dropped from the tenant's own stores,
    /// and no change is announced. It takes no fallback either: with no
    /// live workspace to look in it has no answer of its own.
    ///
    /// In order: the admit is checked, and that the socket's dispatch
    /// minted it; the gate and the cell are judged
    /// ([`Self::with_cell_in`]), the gate open in the admit's generation
    /// first, whatever the cell holds, and the cell then read once without
    /// waiting; and, in one job of the blocking pool with the cell let go,
    /// the gate is judged again, the store is asked for the blob, and the
    /// gate is judged once more before either answer: that the store holds
    /// none, or the delete.
    ///
    /// Refused with nothing deleted: an admit that is not this tenant's own
    /// for this operation, or that a route's mint made; a gate that is
    /// closed or has left the admit's generation, at any of those looks,
    /// whether the store holds the blob or not; and a cell that is held or
    /// empty in that generation. A failed lookup or delete reports the
    /// store error. If the blob goes away between the lookup and deletion,
    /// the store treats the deletion as successful.
    pub(in crate::path_gate) async fn op_session_delete_for_control(
        &self,
        admit: Admit<SessionDelete>,
    ) -> Result<StaleLayout, SessionRefused> {
        let admitted = admit.verify(self).and_then(Admitted::from_control)?;
        let expected = admitted.expected;
        #[cfg(test)]
        let nonce = admitted.source.nonce();
        let SessionQuery { w: key, .. } = admitted.input;
        let workspace = self.with_cell_in(expected, |cell| Arc::clone(&cell.workspace))?;
        // The job outlives this call's borrows.
        let tenant = self.clone();
        run_blocking("delete saved layout", move || {
            // A reset or an import may have moved the gate while the job
            // waited for the pool: the store is then a retired
            // workspace's, and whether it holds the blob answers nothing.
            tenant.open_in(expected)?;
            let kept = workspace.get_session(&key).map(|blob| blob.is_some());
            #[cfg(test)]
            tenant.gate.test_witness().step(Step::Released);
            // Or while the store was read: that it holds no blob is an
            // answer of the workspace as much as the delete is.
            tenant.open_in(expected)?;
            if !kept? {
                return Ok(StaleLayout::Absent);
            }
            workspace.delete_session(&key)?;
            #[cfg(test)]
            tenant.gate.test_witness().effect(EffectRecord {
                nonce,
                generation: expected,
                effect: Effect::Session {
                    op: SessionDelete::ID,
                    key,
                },
            });
            Ok(StaleLayout::Deleted)
        })
        .await
        .map_err(SessionRefused::Unreturned)?
    }

    /// What a session operation does before any effect, once its admit is
    /// verified: judge the gate against `expected`, the generation the
    /// admit was minted in, and look at the cell, without waiting.
    ///
    /// The generation comes first and apart from the gate's openness: a
    /// gate that has left `expected` makes the admit a stale sample,
    /// [`OpRefused::Busy`], whatever the cell holds. A cell that is held,
    /// empty or being filled again is then none, once the generation is
    /// judged again: where the reset or the import that holds the cell, or
    /// emptied it, began a new generation since the first look, the admit
    /// is stale, and that is said before the cell's state is. The gate may
    /// be closed there: a reset and an import close it for as long as they
    /// hold the cell, and a request minted under that hold is current. A
    /// live cell is answered with its workspace only where the gate is
    /// also open in `expected`, judged with the cell's read guard held: a
    /// live cell beside a gate that is closed or has moved on is `Busy`.
    ///
    /// The guard is let go before this returns, so the operation's work
    /// holds no lock.
    fn session_cell_in(&self, expected: u64) -> Result<Option<Arc<Workspace>>, OpRefused> {
        #[cfg(test)]
        self.gate.test_witness().step(Step::Verified);
        self.current_in(expected)?;
        #[cfg(test)]
        self.gate.test_witness().step(Step::Judged);
        let Ok(cell) = self.cell.try_read() else {
            self.current_in(expected)?;
            return Ok(None);
        };
        let Some(cell) = cell.as_ref() else {
            self.current_in(expected)?;
            return Ok(None);
        };
        self.open_in(expected)?;
        #[cfg(test)]
        self.gate.test_witness().step(Step::Checked);
        Ok(Some(Arc::clone(&cell.workspace)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use chan_shell::{ControlRequest, ControlResponse};
    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tokio::sync::broadcast;
    use tower::ServiceExt;

    use super::super::super::PathGate;
    use super::super::row::Endpoint;
    use super::super::test_support::issued;
    use super::super::{Assembly, Issued};
    use super::*;
    use crate::control_socket::open_tests::ready_open_context;
    use crate::control_socket::test_request;
    use crate::route_authority::{OpId, TenantTable, Verb};
    use crate::state::test_support::{make_test_state, workspace_app_state};

    const SESSION: &str = "/api/session";
    /// The window every request of these tests names.
    const WINDOW: &str = "w-1";
    /// The layout blob a write carries, and the one a delete finds.
    const LAYOUT: &[u8] = br#"{"saved":true}"#;

    /// A tenant over a real workspace, as a served tenant holds it: its
    /// cell is live and its gate is open.
    struct Tenant {
        _config: TempDir,
        _root: TempDir,
        workspace: Arc<Workspace>,
        state: Arc<AppState>,
    }

    fn tenant() -> Tenant {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        let state = Arc::new(workspace_app_state(
            library,
            root.path().to_path_buf(),
            Arc::clone(&workspace),
        ));
        Tenant {
            _config: config,
            _root: root,
            workspace,
            state,
        }
    }

    /// The requests of the session route, by what each asks of its window.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ask {
        /// `PUT`: keep the layout.
        Put,
        /// `DELETE`: discard the window.
        Discard,
        /// `DELETE` with `moved=1`: the window's terminal moved away.
        MoveOut,
    }

    impl Ask {
        const ALL: [Self; 3] = [Self::Put, Self::Discard, Self::MoveOut];

        fn request(self) -> Request<Body> {
            let (method, moved, body) = match self {
                Self::Put => ("PUT", "", Body::from(LAYOUT)),
                Self::Discard => ("DELETE", "", Body::empty()),
                Self::MoveOut => ("DELETE", "&moved=1", Body::empty()),
            };
            Request::builder()
                .method(method)
                .uri(format!("{SESSION}?w={WINDOW}&client=c-1{moved}"))
                .body(body)
                .expect("request")
        }

        fn op(self) -> OpId {
            match self {
                Self::Put => OpId::SessionPut,
                Self::Discard | Self::MoveOut => OpId::SessionDelete,
            }
        }

        /// The frame a request of this kind announces once it has run.
        fn frame(self) -> Value {
            match self {
                Self::Put => json!({"kind": "session_changed", "w": WINDOW, "client": "c-1"}),
                Self::Discard | Self::MoveOut => json!({
                    "kind": "session_changed", "w": WINDOW, "client": "c-1", "deleted": true,
                }),
            }
        }

        /// The window once a request of this kind has run on what
        /// [`seed`] left, with the blob in the workspace's store.
        fn done(self) -> Seen {
            Seen {
                persisted: self == Self::Put,
                kept: (self == Self::Put).then(|| LAYOUT.to_vec()),
                ephemeral: None,
                terminals: 0,
            }
        }

        /// The window once a request of this kind has run on what
        /// [`seed`] left, with the blob in the tenant's in-memory map.
        fn fallen_back(self) -> Seen {
            Seen {
                persisted: self == Self::Put,
                kept: None,
                ephemeral: (self == Self::Put).then(|| LAYOUT.to_vec()),
                terminals: 0,
            }
        }
    }

    /// What a session request may change: whether its window is marked
    /// persisted, the blob the workspace's store keeps for the window, the
    /// blob the tenant's in-memory map keeps for it, and how many terminal
    /// sessions the tenant has alive.
    #[derive(Debug, PartialEq, Eq)]
    struct Seen {
        persisted: bool,
        kept: Option<Vec<u8>>,
        ephemeral: Option<Vec<u8>>,
        terminals: usize,
    }

    /// What the tenant holds for the window now; `workspace` is its live
    /// workspace, where it has one.
    fn seen(state: &AppState, workspace: Option<&Workspace>) -> Seen {
        Seen {
            persisted: state.terminal_sessions.is_window_persisted(WINDOW),
            kept: workspace
                .and_then(|workspace| workspace.get_session(WINDOW).expect("the session store")),
            ephemeral: state
                .ephemeral_sessions
                .lock()
                .unwrap()
                .get(WINDOW)
                .cloned(),
            terminals: state.terminal_sessions.len(),
        }
    }

    /// A terminal session bound to the window and left detached: what a
    /// discard of the window reaps.
    fn bind_terminal(state: &AppState) {
        let attached = state
            .terminal_sessions
            .create(crate::terminal_sessions::CreateOptions {
                size: portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                },
                tab_name: None,
                tab_group: None,
                window_id: Some(WINDOW.to_owned()),
                mcp_env: false,
                cwd: None,
                command: Some("sleep 30".into()),
                env: Default::default(),
                profile: None,
            })
            .expect("a terminal session");
        drop(attached);
    }

    /// Leave the window as a request of `ask` changes most of it: untouched
    /// for a write; for a delete marked persisted, with its blob kept, in
    /// the workspace's store where `workspace` is the tenant's live one and
    /// in the in-memory map otherwise, and, for a discard, with one
    /// terminal session bound to it.
    fn seed(state: &AppState, workspace: Option<&Workspace>, ask: Ask) {
        if ask == Ask::Put {
            return;
        }
        state.terminal_sessions.mark_window_persisted(WINDOW);
        match workspace {
            Some(workspace) => workspace
                .put_session(WINDOW, LAYOUT)
                .expect("the session store"),
            None => {
                state
                    .ephemeral_sessions
                    .lock()
                    .unwrap()
                    .insert(WINDOW.to_owned(), LAYOUT.to_vec());
            }
        }
        if ask == Ask::Discard {
            bind_terminal(state);
        }
    }

    /// Reap the terminal session [`seed`] bound to the window for a discard
    /// that was refused: it is still alive and still the window's.
    fn reap_seeded(state: &AppState, ask: Ask, name: &str) {
        if ask == Ask::Discard {
            assert_eq!(
                state.terminal_sessions.forget_window(WINDOW),
                1,
                "{name}: the window's terminal session was alive"
            );
        }
    }

    /// `ask` through the workspace tenant's own router over `state`.
    async fn ask_workspace(state: &Arc<AppState>, ask: Ask) -> Response {
        crate::router(Arc::clone(state))
            .oneshot(ask.request())
            .await
            .expect("infallible router")
    }

    async fn json(response: Response) -> Value {
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body");
        serde_json::from_slice(&body).expect("a JSON answer")
    }

    /// The refusal of a request whose admit is a stale sample of the gate,
    /// or meets a closed gate beside a live cell: 503 `path_busy` with
    /// `Retry-After: 1`, to a request its row's mint issued a ticket.
    async fn assert_path_busy(response: Response, name: &str) {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
        assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
        assert!(issued(&response).ticket, "{name}: the request was minted");
        assert_eq!(json(response).await["code"], "path_busy", "{name}");
    }

    /// The tenant's gate recorded nothing: no effect, no admission of a
    /// path, and no branch.
    fn assert_no_record(state: &AppState, name: &str) {
        let log = state.workspace.gate.test_witness();
        assert_eq!(log.effects(), [], "{name}");
        assert_eq!(log.admissions(), [], "{name}");
        assert_eq!(log.branches(), [], "{name}");
    }

    /// Every `session_changed` frame sent on the tenant's bus since
    /// `events` was subscribed or last read.
    fn session_frames(events: &mut broadcast::Receiver<String>) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            match events.try_recv() {
                Ok(frame) => {
                    let frame: Value = serde_json::from_str(&frame).expect("a JSON frame");
                    if frame["kind"] == "session_changed" {
                        frames.push(frame);
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return frames,
            }
        }
    }

    /// Note each step the operations at `state`'s gate reach, and run
    /// `disturb` on the gate when one reaches `at`: after the request's
    /// mint, its row's extraction and its admit's verification, between
    /// two of the operation's checks.
    fn watch(
        state: &Arc<AppState>,
        at: Step,
        mut disturb: impl FnMut(&PathGate) + Send + 'static,
    ) -> Arc<Mutex<Vec<Step>>> {
        let steps = Arc::new(Mutex::new(Vec::new()));
        state.workspace.gate.test_witness().on_step({
            let gate = Arc::downgrade(&state.workspace.gate);
            let steps = Arc::clone(&steps);
            move |step: Step| {
                steps.lock().unwrap().push(step);
                if step == at {
                    disturb(&gate.upgrade().expect("the tenant's gate"));
                }
            }
        });
        steps
    }

    /// Note each step the operations at `state`'s gate reach.
    fn watch_steps(state: &Arc<AppState>) -> Arc<Mutex<Vec<Step>>> {
        watch(state, Step::Verified, |_: &PathGate| {})
    }

    /// A write through the tenant's own router, on a live cell: the blob is
    /// in the workspace's store and nowhere else, the window is marked, the
    /// change is announced, and the request's one effect record is written
    /// under its nonce, in the generation it was minted in. No path is
    /// admitted and no branch is taken.
    #[tokio::test]
    async fn a_put_on_a_live_cell_stores_the_blob_marks_the_window_and_writes_one_record() {
        let tenant = tenant();
        let (state, workspace) = (&tenant.state, Some(&*tenant.workspace));
        let generation = state.workspace.gate.test_generation();
        let mut events = state.events_tx.subscribe();
        let steps = watch_steps(state);
        let response = ask_workspace(state, Ask::Put).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let issued = issued(&response);
        assert!(issued.ticket, "the workspace's row holds a ticket");
        assert_eq!(
            *steps.lock().unwrap(),
            [Step::Verified, Step::Judged, Step::Checked],
            "the operation found a live cell"
        );
        assert_eq!(seen(state, workspace), Ask::Put.done());
        assert_one_record(state, Ask::Put, issued, generation);
        assert_eq!(session_frames(&mut events), [Ask::Put.frame()]);
    }

    /// The request `issued` names left one effect record, its own, in
    /// `generation`, and nothing else at the gate.
    fn assert_one_record(state: &AppState, ask: Ask, issued: Issued, generation: u64) {
        let log = state.workspace.gate.test_witness();
        let record = EffectRecord {
            nonce: issued.nonce,
            generation,
            effect: Effect::Session {
                op: ask.op(),
                key: WINDOW.into(),
            },
        };
        assert_eq!(
            log.effects_of(issued.nonce),
            std::slice::from_ref(&record),
            "{ask:?}"
        );
        assert_eq!(
            log.effects(),
            [record],
            "{ask:?}: no effect of another request"
        );
        assert_eq!(
            log.admissions(),
            [],
            "{ask:?}: the operation admits no path"
        );
        assert_eq!(log.branches(), [], "{ask:?}: no branch is taken");
    }

    /// A delete through the tenant's own router, on a live cell: the blob
    /// is gone from the workspace's store, the window is unpersisted, the
    /// change is announced, and the request's one effect record is written.
    /// A discard reaps the window's terminal session; a move-out leaves it
    /// alive for the window its terminal moved to.
    #[tokio::test]
    async fn a_delete_on_a_live_cell_drops_the_blob_releases_the_window_and_writes_one_record() {
        for ask in [Ask::Discard, Ask::MoveOut] {
            let name = format!("{ask:?}");
            let tenant = tenant();
            let (state, workspace) = (&tenant.state, Some(&*tenant.workspace));
            seed(state, workspace, ask);
            if ask == Ask::MoveOut {
                bind_terminal(state);
            }
            let generation = state.workspace.gate.test_generation();
            let mut events = state.events_tx.subscribe();
            let steps = watch_steps(state);
            let response = ask_workspace(state, ask).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{name}");
            let issued = issued(&response);
            assert!(issued.ticket, "{name}: the workspace's row holds a ticket");
            assert_eq!(
                *steps.lock().unwrap(),
                [Step::Verified, Step::Judged, Step::Checked],
                "{name}: the operation found a live cell"
            );
            assert_eq!(
                seen(state, workspace),
                Seen {
                    terminals: usize::from(ask == Ask::MoveOut),
                    ..ask.done()
                },
                "{name}"
            );
            assert_one_record(state, ask, issued, generation);
            assert_eq!(session_frames(&mut events), [ask.frame()], "{name}");
            if ask == Ask::MoveOut {
                // The session the move-out spared is alive and still bound
                // to the window: close it here, as the test's own.
                assert_eq!(
                    state
                        .terminal_sessions
                        .close_for_window(WINDOW, crate::terminal_sessions::CloseReason::Explicit),
                    1,
                    "{name}"
                );
            }
        }
    }

    /// A write the workspace's store refuses, here for its key: the answer
    /// is the store's own, after the window was marked, with no record and
    /// nothing announced.
    #[tokio::test]
    async fn a_put_the_store_refuses_is_answered_after_its_window_is_marked() {
        const HIDDEN: &str = ".hidden";
        let tenant = tenant();
        let state = &tenant.state;
        let refusal = tenant
            .workspace
            .put_session(HIDDEN, LAYOUT)
            .expect_err("the store refuses a key with a leading dot");
        let mut events = state.events_tx.subscribe();
        let response = crate::router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("{SESSION}?w={HIDDEN}"))
                    .body(Body::from(LAYOUT))
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(
            response.status(),
            crate::error::err_from(&refusal).status(),
            "the store's own refusal"
        );
        assert!(!response.status().is_success());
        assert!(state.terminal_sessions.is_window_persisted(HIDDEN));
        assert_no_record(state, "a write the store refused");
        assert!(session_frames(&mut events).is_empty());
    }

    /// The gate begins a new generation between a request's mint and its
    /// operation's first look at the gate, on a live cell whose gate stays
    /// open: the request is a stale sample. It is answered 503 `path_busy`
    /// with `Retry-After: 1`, its window is neither marked, unpersisted nor
    /// reaped, no blob is written or deleted, in the workspace's store or
    /// in the tenant's own, nothing is announced, and no record is written.
    #[tokio::test]
    async fn a_stale_session_request_on_a_live_cell_touches_no_window_and_writes_nothing() {
        for ask in Ask::ALL {
            let name = format!("{ask:?}");
            let tenant = tenant();
            let (state, workspace) = (&tenant.state, Some(&*tenant.workspace));
            seed(state, workspace, ask);
            let before = seen(state, workspace);
            let mut events = state.events_tx.subscribe();
            let steps = watch(state, Step::Verified, |gate: &PathGate| {
                gate.test_advance_generation();
            });
            let response = ask_workspace(state, ask).await;
            assert_path_busy(response, &name).await;
            assert_eq!(
                *steps.lock().unwrap(),
                [Step::Verified],
                "{name}: the generation moved once, and the operation went no further"
            );
            assert!(
                state.workspace.gate.test_open(),
                "{name}: the gate stayed open"
            );
            assert_eq!(seen(state, workspace), before, "{name}");
            assert_no_record(state, &name);
            assert!(session_frames(&mut events).is_empty(), "{name}");
            reap_seeded(state, ask, &name);
        }
    }

    /// The gate moves between an operation's two looks at it, on a live
    /// cell: after the generation was found current, and before the gate is
    /// judged open beside the cell. Whether it began a new generation or
    /// closed in its own, the request is answered 503 `path_busy` with no
    /// effect on its window, nothing written or deleted, and no record.
    #[tokio::test]
    async fn a_gate_that_moves_between_a_session_operations_two_looks_refuses_it() {
        for ask in Ask::ALL {
            for (moved, disturb) in [
                (
                    "a new generation",
                    (|gate: &PathGate| gate.test_advance_generation()) as fn(&PathGate),
                ),
                ("a closed gate", |gate: &PathGate| gate.test_close()),
            ] {
                let name = format!("{ask:?}, {moved}");
                let tenant = tenant();
                let (state, workspace) = (&tenant.state, Some(&*tenant.workspace));
                seed(state, workspace, ask);
                let before = seen(state, workspace);
                let mut events = state.events_tx.subscribe();
                let steps = watch(state, Step::Judged, disturb);
                let response = ask_workspace(state, ask).await;
                assert_path_busy(response, &name).await;
                assert_eq!(
                    *steps.lock().unwrap(),
                    [Step::Verified, Step::Judged],
                    "{name}: the operation went no further than its second look"
                );
                assert_eq!(seen(state, workspace), before, "{name}");
                assert_no_record(state, &name);
                assert!(session_frames(&mut events).is_empty(), "{name}");
                reap_seeded(state, ask, &name);
            }
        }
    }

    /// The row a real request to the session route of `state`'s workspace
    /// tenant hands its handler: minted by the row's mint and taken by the
    /// row's extractor, in a handler registered at the row through a real
    /// assembly, which hands the row out in place of consuming it. The
    /// endpoint has a row on each tenant, so the table is named here.
    async fn minted_workspace_row<E: Endpoint>(state: &Arc<AppState>, verb: Verb) -> Row<E> {
        let (handed, row) = tokio::sync::oneshot::channel();
        let handed = Arc::new(Mutex::new(Some(handed)));
        let capture = move |row: Row<E>| {
            let handed = Arc::clone(&handed);
            async move {
                let handed = handed.lock().unwrap().take().expect("one request");
                let _ = handed.send(row);
            }
        };
        let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
        let (method, router) = match verb {
            Verb::Put => ("PUT", assembly.put(SESSION, capture)),
            Verb::Delete => ("DELETE", assembly.delete(SESSION, capture)),
            other => panic!("no session route for {other:?}"),
        };
        let response = router
            .with_state(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(SESSION)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::OK);
        row.await.expect("the handler took the row")
    }

    /// The query of a request that names the tests' window.
    fn query() -> SessionQuery {
        let uri: axum::http::Uri = format!("{SESSION}?w={WINDOW}&client=c-1")
            .parse()
            .expect("a request target");
        let axum::extract::Query(query) =
            axum::extract::Query::<SessionQuery>::try_from_uri(&uri).expect("a session query");
        query
    }

    /// The admit of a write that a real request to `state`'s own row
    /// yields.
    async fn put_admit(state: &Arc<AppState>) -> Admit<SessionPut> {
        let row = minted_workspace_row::<PutSession>(state, Verb::Put).await;
        match row.resolve((query(), Bytes::from_static(LAYOUT))).await {
            ByTenant::Workspace(admit) => admit,
            ByTenant::Terminal(_) | ByTenant::Refused(_) => {
                panic!("the workspace's row gives the operation's admit")
            }
        }
    }

    /// The admit of a discard that a real request to `state`'s own row
    /// yields.
    async fn delete_admit(state: &Arc<AppState>) -> Admit<SessionDelete> {
        let row = minted_workspace_row::<DeleteSession>(state, Verb::Delete).await;
        match row.resolve(query()).await {
            ByTenant::Workspace(admit) => admit,
            ByTenant::Terminal(_) | ByTenant::Refused(_) => {
                panic!("the workspace's row gives the operation's admit")
            }
        }
    }

    /// What an operation answers an admit that is not its tenant's own.
    async fn assert_identity_refused(refused: SessionRefused) {
        assert!(matches!(refused, SessionRefused::Op(OpRefused::Identity)));
        let response = refused.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            json(response).await,
            json!({"error": "operation identity mismatch"})
        );
    }

    /// Two tenants in one generation: an admit one minted, handed to the
    /// other's operation, is refused as an invariant broken, before the
    /// operation looks at the gate or the cell. The other's window is
    /// neither marked, unpersisted nor reaped, its blob is neither written
    /// nor deleted, and neither tenant records anything. The tenant's own
    /// admit, minted the same way, runs. No production path carries an
    /// admit across tenants; the test hands it over itself.
    #[tokio::test]
    async fn another_tenants_session_admit_touches_no_window() {
        let ours = tenant();
        let theirs = tenant();
        let (state, workspace) = (&ours.state, Some(&*ours.workspace));
        assert_eq!(
            state.workspace.gate.test_generation(),
            theirs.state.workspace.gate.test_generation()
        );
        let steps = watch_steps(state);

        // A write.
        let before = seen(state, workspace);
        let foreign = put_admit(&theirs.state).await;
        let Err(refused) = state.workspace.op_session_put(state, foreign).await else {
            panic!("another tenant's write ran");
        };
        assert_identity_refused(refused).await;
        assert_eq!(seen(state, workspace), before, "a write");
        let own = put_admit(state).await;
        let Ok(SessionEnd::Done) = state.workspace.op_session_put(state, own).await else {
            panic!("the tenant's own write did not run");
        };
        assert_eq!(seen(state, workspace), Ask::Put.done());
        assert_eq!(
            *steps.lock().unwrap(),
            [Step::Verified, Step::Judged, Step::Checked],
            "only the tenant's own admit reached the operation's checks"
        );
        assert_eq!(
            state.workspace.gate.test_witness().effects().len(),
            1,
            "the own write's record"
        );

        // A discard, of the window the write left marked, with its blob
        // kept and a terminal session bound to it.
        bind_terminal(state);
        let before = seen(state, workspace);
        let foreign = delete_admit(&theirs.state).await;
        let Err(refused) = state.workspace.op_session_delete(state, foreign).await else {
            panic!("another tenant's discard ran");
        };
        assert_identity_refused(refused).await;
        assert_eq!(seen(state, workspace), before, "a discard");
        assert_eq!(
            state.workspace.gate.test_witness().effects().len(),
            1,
            "no record of a discard"
        );
        let own = delete_admit(state).await;
        let Ok(SessionEnd::Done) = state.workspace.op_session_delete(state, own).await else {
            panic!("the tenant's own discard did not run");
        };
        assert_eq!(seen(state, workspace), Ask::Discard.done());
        assert_eq!(state.workspace.gate.test_witness().effects().len(), 2);

        // The tenant whose admits were handed over did nothing.
        assert_eq!(
            seen(&theirs.state, Some(&*theirs.workspace)),
            Seen {
                persisted: false,
                kept: None,
                ephemeral: None,
                terminals: 0,
            }
        );
        assert_no_record(&theirs.state, "the tenant that minted the foreign admits");
    }

    /// How a cell holds no live workspace.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum NotLive {
        /// Empty.
        Empty,
        /// Held by a writer, as a reset and an import hold it.
        Held,
    }

    /// A request minted before the gate began a new generation, whose
    /// operation then finds no live cell: its sample is stale, and it is
    /// told so, 503 `path_busy` with `Retry-After: 1`, in place of the
    /// fallback a current request takes there. Its window is neither
    /// marked, unpersisted nor reaped, the tenant's in-memory map is as it
    /// was, nothing is announced and nothing is recorded. So it is whether
    /// the cell is empty or held by a writer that closed the gate into the
    /// new generation, as a reset's first fence does, and whether the
    /// generation moved before the operation's first look at the gate or
    /// between that look and its read of the cell.
    #[tokio::test]
    async fn a_stale_session_request_meeting_no_live_cell_takes_no_fallback() {
        for cell in [NotLive::Empty, NotLive::Held] {
            for at in [Step::Verified, Step::Judged] {
                for ask in Ask::ALL {
                    let name = format!("{ask:?}, {cell:?} cell, at {at:?}");
                    let state = make_test_state(false);
                    seed(&state, None, ask);
                    let before = seen(&state, None);
                    let mut events = state.events_tx.subscribe();
                    let held = Arc::new(Mutex::new(None));
                    let steps = watch(&state, at, {
                        let lock = Arc::clone(&state.workspace.cell);
                        let held = Arc::clone(&held);
                        move |gate: &PathGate| {
                            if cell == NotLive::Held {
                                let guard = Arc::clone(&lock)
                                    .try_write_owned()
                                    .expect("the cell is free");
                                gate.test_close();
                                *held.lock().unwrap() = Some(guard);
                            }
                            gate.test_advance_generation();
                        }
                    });
                    let response = ask_workspace(&state, ask).await;
                    assert_path_busy(response, &name).await;
                    assert_eq!(
                        steps.lock().unwrap().last(),
                        Some(&at),
                        "{name}: the operation went no further than the check after the move"
                    );
                    assert_eq!(
                        held.lock().unwrap().is_some(),
                        cell == NotLive::Held,
                        "{name}"
                    );
                    assert_eq!(seen(&state, None), before, "{name}");
                    assert_no_record(&state, &name);
                    assert!(session_frames(&mut events).is_empty(), "{name}");
                    reap_seeded(&state, ask, &name);
                }
            }
        }
    }

    /// A request that finds no live cell in its own generation takes the
    /// fallback, whether the gate is open or closed: its window is marked,
    /// or unpersisted and reaped, the blob is written to the tenant's
    /// in-memory map, or removed from it, and the change is announced,
    /// with a ticket issued, no path admitted and no record written. A
    /// closed gate beside an empty cell is one closed in the generation
    /// the request was minted in; beside a held cell it is what a reset
    /// leaves from its first fence on, closed into a new generation, in
    /// which the request is minted.
    #[tokio::test]
    async fn a_session_request_meeting_no_live_cell_in_its_own_generation_takes_the_fallback() {
        for cell in [NotLive::Empty, NotLive::Held] {
            for closed in [false, true] {
                for ask in Ask::ALL {
                    let name = format!("{ask:?}, {cell:?} cell, gate closed: {closed}");
                    let state = make_test_state(false);
                    seed(&state, None, ask);
                    let _held = (cell == NotLive::Held).then(|| {
                        Arc::clone(&state.workspace.cell)
                            .try_write_owned()
                            .expect("the cell is free")
                    });
                    if closed {
                        state.workspace.gate.test_close();
                        if cell == NotLive::Held {
                            state.workspace.gate.test_advance_generation();
                        }
                    }
                    let generation = state.workspace.gate.test_generation();
                    let mut events = state.events_tx.subscribe();
                    let steps = watch_steps(&state);
                    let response = ask_workspace(&state, ask).await;
                    assert_eq!(response.status(), StatusCode::NO_CONTENT, "{name}");
                    assert!(issued(&response).ticket, "{name}: the row holds a ticket");
                    assert_eq!(
                        *steps.lock().unwrap(),
                        [Step::Verified, Step::Judged],
                        "{name}: the operation found no live cell"
                    );
                    assert_eq!(seen(&state, None), ask.fallen_back(), "{name}");
                    assert_no_record(&state, &name);
                    assert_eq!(session_frames(&mut events), [ask.frame()], "{name}");
                    assert_eq!(state.workspace.gate.test_generation(), generation, "{name}");
                    assert_eq!(state.workspace.gate.test_open(), !closed, "{name}");
                }
            }
        }
    }

    /// The blob a terminal tenant keeps for the window: in its blob dir
    /// where it has one, else in its in-memory map.
    fn terminal_blob(state: &AppState) -> Option<Vec<u8>> {
        match &state.terminal_session_dir {
            Some(dir) => crate::terminal_blob::get(dir, WINDOW).expect("the blob dir"),
            None => state
                .ephemeral_sessions
                .lock()
                .unwrap()
                .get(WINDOW)
                .cloned(),
        }
    }

    /// A terminal tenant's session rows hold no ticket and run no
    /// operation: a write marks the window and keeps the blob in the
    /// tenant's own store, a delete unpersists the window and drops the
    /// blob, on a tenant with a blob dir and on one without, and neither
    /// reaches an operation's checks or leaves anything at the gate. The
    /// gate's life is nothing to them: the delete is answered the same
    /// with the gate closed into a new generation.
    #[tokio::test]
    async fn the_terminal_tenants_session_rows_hold_no_ticket_and_never_reach_the_operation() {
        let dir = TempDir::new().expect("a blob dir");
        for durable in [false, true] {
            let name = format!("blob dir: {durable}");
            let mut state = make_test_state(false);
            if durable {
                Arc::get_mut(&mut state)
                    .expect("the state's one owner")
                    .terminal_session_dir = Some(dir.path().to_path_buf());
            }
            let steps = watch_steps(&state);
            let mut events = state.events_tx.subscribe();

            let response = crate::terminal_router(Arc::clone(&state))
                .oneshot(Ask::Put.request())
                .await
                .expect("infallible router");
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{name}");
            assert!(!issued(&response).ticket, "{name}: the row holds no ticket");
            assert!(
                state.terminal_sessions.is_window_persisted(WINDOW),
                "{name}"
            );
            assert_eq!(
                terminal_blob(&state).as_deref(),
                Some(LAYOUT),
                "{name}: the blob is in the tenant's own store"
            );
            assert_eq!(session_frames(&mut events), [Ask::Put.frame()], "{name}");

            state.workspace.gate.test_close();
            state.workspace.gate.test_advance_generation();
            let response = crate::terminal_router(Arc::clone(&state))
                .oneshot(Ask::Discard.request())
                .await
                .expect("infallible router");
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "{name}");
            assert!(!issued(&response).ticket, "{name}: the row holds no ticket");
            assert!(
                !state.terminal_sessions.is_window_persisted(WINDOW),
                "{name}"
            );
            assert_eq!(terminal_blob(&state), None, "{name}");
            assert_eq!(
                session_frames(&mut events),
                [Ask::Discard.frame()],
                "{name}"
            );

            assert_eq!(
                *steps.lock().unwrap(),
                [],
                "{name}: no operation's check was reached"
            );
            assert_no_record(&state, &name);
        }
    }

    /// A write with no window key passed the row's mint and is refused by
    /// its query's extractor: the context it was issued is dropped unused,
    /// so no operation runs, nothing is stored and nothing is recorded.
    #[tokio::test]
    async fn a_session_put_with_no_window_key_is_rejected_by_its_query() {
        let tenant = tenant();
        let state = &tenant.state;
        let steps = watch_steps(state);
        let response = crate::router(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(SESSION)
                    .body(Body::from(LAYOUT))
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            issued(&response).ticket,
            "the request held its row's ticket when its query was refused"
        );
        assert_eq!(*steps.lock().unwrap(), [], "no operation ran");
        assert_eq!(
            tenant.workspace.list_sessions().expect("the session store"),
            Vec::<String>::new()
        );
        assert_no_record(state, "a rejected write");
    }

    /// `cs window rm` of the tests' window, on a tenant with no desktop
    /// and no host: no window is removed, so the close comes to the delete
    /// of the layout the window left behind
    /// ([`TenantWorkspace::op_session_delete_for_control`]).
    fn close_of_the_window() -> ControlRequest {
        ControlRequest::WindowClose {
            id: WINDOW.into(),
            force: false,
            cancel_on_eof: false,
        }
    }

    #[tokio::test]
    async fn stale_layout_delete_reports_a_store_failure() {
        let tenant = tenant();
        let state = &tenant.state;
        tenant.workspace.put_session(WINDOW, LAYOUT).unwrap();
        let blob = tenant.workspace.paths().sessions.join(WINDOW);
        let replaced = blob.clone();
        watch(state, Step::Released, move |_| {
            std::fs::remove_file(&replaced).unwrap();
            std::fs::create_dir(&replaced).unwrap();
        });

        let told = test_request(close_of_the_window(), &ready_open_context(state)).await;
        assert!(blob.is_dir());
        assert!(
            matches!(&told, ControlResponse::Error { message } if message.contains("saved layout") && message.contains("delete")),
            "failed unlink: {told:?}"
        );
        assert_no_record(state, "failed unlink");
    }

    #[tokio::test]
    async fn stale_layout_delete_distinguishes_an_unreadable_blob_from_a_missing_one() {
        let tenant = tenant();
        let state = &tenant.state;
        let ctx = ready_open_context(state);
        let absent = test_request(close_of_the_window(), &ctx).await;
        assert!(
            matches!(&absent, ControlResponse::Error { message } if message == &format!("no window or saved layout for {WINDOW}")),
            "{absent:?}"
        );
        std::fs::create_dir_all(tenant.workspace.paths().sessions.join(WINDOW)).unwrap();
        let failed = test_request(close_of_the_window(), &ctx).await;
        assert!(
            matches!(&failed, ControlResponse::Error { message } if message.contains("cannot delete saved layout")),
            "{failed:?}"
        );
        assert_no_record(state, "failed lookup");
    }

    #[tokio::test]
    async fn stale_layout_delete_is_idempotent_if_the_blob_disappears() {
        let tenant = tenant();
        let state = &tenant.state;
        tenant.workspace.put_session(WINDOW, LAYOUT).unwrap();
        let blob = tenant.workspace.paths().sessions.join(WINDOW);
        watch(state, Step::Released, move |_| {
            std::fs::remove_file(&blob).unwrap();
        });
        let told = test_request(close_of_the_window(), &ready_open_context(state)).await;
        assert!(
            matches!(&told, ControlResponse::Ok { message } if message == &format!("deleted saved layout for {WINDOW} (no live window)")),
            "{told:?}"
        );
    }

    /// A window close of a window that left no layout in the workspace's
    /// store, run through the control socket's own dispatch, whose gate
    /// begins a new generation, or closes in its own, when the close's
    /// delete reaches `at`. Either way the close answers busy, not that
    /// nothing by the window's id exists: the look found no layout in a
    /// workspace the moved gate does not vouch for. The delete goes no
    /// further than its look at the gate after the move, the window is as
    /// it was, nothing is announced and nothing is recorded.
    async fn assert_a_close_with_no_layout_answers_busy_when_its_gate_moves_at(at: Step) {
        for (moved, disturb) in [
            (
                "a new generation",
                (|gate: &PathGate| gate.test_advance_generation()) as fn(&PathGate),
            ),
            ("a closed gate", |gate: &PathGate| gate.test_close()),
        ] {
            let name = format!("{moved}, at {at:?}");
            let tenant = tenant();
            let (state, workspace) = (&tenant.state, Some(&*tenant.workspace));
            state.terminal_sessions.mark_window_persisted(WINDOW);
            let before = seen(state, workspace);
            assert_eq!(
                before.kept, None,
                "{name}: fixture: the store holds no layout"
            );
            let ctx = ready_open_context(state);
            let mut events = state.events_tx.subscribe();
            let steps = watch(state, at, disturb);

            let told = test_request(close_of_the_window(), &ctx).await;
            assert!(
                matches!(
                    &told,
                    ControlResponse::Error { message } if message == crate::error::WORKSPACE_BUSY
                ),
                "{name}: the close answered {told:?}"
            );
            assert_eq!(
                steps.lock().unwrap().last(),
                Some(&at),
                "{name}: the delete went no further than its look after the move"
            );
            assert_eq!(seen(state, workspace), before, "{name}");
            assert_no_record(state, &name);
            assert!(session_frames(&mut events).is_empty(), "{name}");
        }
    }

    /// The gate moves once the close's delete has read the cell and before
    /// the delete's job looks for the layout.
    #[tokio::test]
    async fn a_window_close_whose_gate_moves_before_it_finds_no_layout_answers_busy() {
        assert_a_close_with_no_layout_answers_busy_when_its_gate_moves_at(Step::Checked).await;
    }

    /// The gate moves once the close's delete has looked for the layout
    /// and found none.
    #[tokio::test]
    async fn a_window_close_whose_gate_moves_after_it_finds_no_layout_answers_busy() {
        assert_a_close_with_no_layout_answers_busy_when_its_gate_moves_at(Step::Released).await;
    }
}

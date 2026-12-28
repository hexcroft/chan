//! Typed operations on a workspace's settings and on the state it derives
//! from its own files. None admits a path at the gate: each checks its admit
//! and then runs its effect on the cell, in the generation the admit was
//! minted in ([`TenantWorkspace::with_cell_in`]).

use super::super::op::{Admit, Admitted, OpRefused, RequestRebuild};
use super::super::TenantWorkspace;

impl TenantWorkspace {
    /// Queue a full rebuild of the workspace's search index and graph with
    /// the indexer of the cell as it is now. The rebuild itself runs in the
    /// background; this answers once it is queued.
    ///
    /// Refused with nothing queued: an admit that is not this tenant's own
    /// for this operation, a gate that is closed or has left the generation
    /// the admit was minted in, and a cell that is held or empty in that
    /// generation. The request is queued with the cell held, so a request
    /// minted before a reset or an import never reaches the indexer of the
    /// workspace that came after its own, nor its own workspace once a
    /// reset has put it back.
    pub(crate) fn op_request_rebuild(&self, admit: Admit<RequestRebuild>) -> Result<(), OpRefused> {
        let Admitted {
            input: (),
            expected,
            #[cfg(test)]
            source,
        } = admit.verify(self)?;
        self.with_cell_in(expected, |cell| {
            cell.indexer.request_rebuild();
            #[cfg(test)]
            {
                use super::super::op::{Source, TypedOp};
                use super::super::witness::{Effect, EffectRecord};

                let Source::Http { nonce, .. } = source;
                self.gate.test_witness().effect(EffectRecord {
                    nonce,
                    generation: expected,
                    effect: Effect::Admin {
                        op: RequestRebuild::ID,
                        setting: "index",
                        value: "rebuild".into(),
                    },
                });
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::Router;
    use chan_workspace::{Workspace, WorkspaceGeneration};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::super::super::endpoint::PostIndexRebuild;
    use super::super::super::witness::{Effect, EffectRecord, Step};
    use super::super::super::{PathGate, Row, WorkspaceCellLock};
    use super::super::{Assembly, Issued, MintWitness};
    use super::*;
    use crate::route_authority::{OpId, TenantTable};
    use crate::state::test_support::{make_test_state, workspace_app_state};
    use crate::state::AppState;

    const REBUILD: &str = "/api/index/rebuild";

    /// A tenant over a real workspace with its indexer, as a served tenant
    /// holds them once its records are loaded: the gate is open.
    struct Tenant {
        _config: TempDir,
        _root: TempDir,
        workspace: Arc<Workspace>,
        state: Arc<AppState>,
    }

    fn tenant(settings_disabled: bool) -> Tenant {
        let config = TempDir::new().expect("config dir");
        let root = TempDir::new().expect("workspace root");
        let library =
            chan_workspace::Library::open_at(config.path().join("config.toml")).expect("library");
        library.register_workspace(root.path()).expect("register");
        let workspace = library.open_workspace(root.path()).expect("open workspace");
        let state = Arc::new(AppState {
            settings_disabled,
            ..workspace_app_state(library, root.path().to_path_buf(), Arc::clone(&workspace))
        });
        Tenant {
            _config: config,
            _root: root,
            workspace,
            state,
        }
    }

    /// The newest generation the workspace's recovery was asked to reach,
    /// read once no pass is pending or running: a rebuild request raises it
    /// before the request is answered, and nothing else does in a workspace
    /// no file of which changes.
    async fn asked(workspace: &Workspace) -> WorkspaceGeneration {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !workspace.recovery_status().is_ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the workspace's recovery settles");
        workspace.recovery_status().generation
    }

    async fn post(router: &Router) -> Response {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(REBUILD)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    fn issued(response: &Response) -> Issued {
        response
            .extensions()
            .get::<MintWitness>()
            .expect("the request passed the row's mint")
            .issued
            .expect("the mint issued a slot")
    }

    async fn json(response: Response) -> serde_json::Value {
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body");
        serde_json::from_slice(&body).expect("a JSON answer")
    }

    /// A real request through the tenant's own router: the rebuild is
    /// queued, the request's one effect record is written under its nonce
    /// and in the generation it was minted in, and no path is admitted.
    #[tokio::test]
    async fn a_rebuild_request_writes_its_one_effect_record_and_admits_no_path() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let issued = issued(&response);
        assert!(issued.ticket, "the row holds a ticket");
        assert_eq!(json(response).await, serde_json::json!({"queued": true}));

        let log = tenant.state.gate.test_witness();
        let record = EffectRecord {
            nonce: issued.nonce,
            generation: tenant.state.gate.test_generation(),
            effect: Effect::Admin {
                op: OpId::RequestRebuild,
                setting: "index",
                value: "rebuild".into(),
            },
        };
        assert_eq!(log.effects_of(issued.nonce), std::slice::from_ref(&record));
        assert_eq!(log.effects(), [record], "no effect of another request");
        assert_eq!(log.admissions(), [], "the operation admits no path");
        assert!(
            tenant.workspace.recovery_status().generation > before,
            "the rebuild was asked of the workspace's recovery"
        );
    }

    /// The admit a real request to `state`'s own rebuild row yields: minted
    /// by the row's mint and taken by the row's extractor, and handed out of
    /// the handler in place of the operation.
    async fn minted_admit(state: &Arc<AppState>) -> Admit<RequestRebuild> {
        let (handed, admit) = tokio::sync::oneshot::channel();
        let handed = Arc::new(Mutex::new(Some(handed)));
        let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
        let router = assembly
            .post(REBUILD, move |row: Row<PostIndexRebuild>| {
                let handed = Arc::clone(&handed);
                async move {
                    let handed = handed.lock().unwrap().take().expect("one request");
                    let _ = handed.send(row.admit(()));
                }
            })
            .with_state(Arc::clone(state));
        assert_eq!(post(&router).await.status(), StatusCode::OK);
        admit.await.expect("the handler took the row")
    }

    /// Two tenants in the same generation: an admit one minted, handed to
    /// the other's operation, is refused as an invariant broken, with no
    /// rebuild asked and no record written. No production path carries an
    /// admit across tenants; the test hands it over itself.
    #[tokio::test]
    async fn an_admit_minted_by_another_tenant_is_refused_with_nothing_done() {
        let ours = tenant(false);
        let theirs = tenant(false);
        assert_eq!(
            ours.state.gate.test_generation(),
            theirs.state.gate.test_generation()
        );
        let before = asked(&ours.workspace).await;
        let foreign = minted_admit(&theirs.state).await;
        let refused = ours
            .state
            .workspace
            .op_request_rebuild(foreign)
            .expect_err("another tenant's admit");
        assert!(matches!(refused, OpRefused::Identity), "{refused:?}");
        let response = refused.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error": "operation identity mismatch"})
        );
        assert_eq!(ours.state.gate.test_witness().effects(), []);
        assert_eq!(theirs.state.gate.test_witness().effects(), []);
        assert_eq!(ours.workspace.recovery_status().generation, before);

        // The tenant's own admit, minted the same way, runs.
        let own = minted_admit(&ours.state).await;
        ours.state
            .workspace
            .op_request_rebuild(own)
            .expect("the tenant's own admit");
        assert_eq!(ours.state.gate.test_witness().effects().len(), 1);
    }

    /// A gate that leaves the request's generation, or closes, between the
    /// mint and the operation's first look at it: the tenant's own router
    /// answers 503 `path_busy` with `Retry-After: 1`, asks no rebuild and
    /// writes no record.
    #[tokio::test]
    async fn a_gate_that_moved_on_after_the_mint_refuses_the_rebuild() {
        for (name, disturb) in [
            (
                "a new generation",
                (|gate: &PathGate| gate.test_advance_generation()) as fn(&PathGate),
            ),
            ("a closed gate", |gate: &PathGate| gate.test_close()),
        ] {
            let tenant = tenant(false);
            let before = asked(&tenant.workspace).await;
            let disturbed = Arc::new(AtomicUsize::new(0));
            tenant.state.gate.test_witness().on_step({
                let gate = Arc::downgrade(&tenant.state.gate);
                let disturbed = Arc::clone(&disturbed);
                move |step: Step| {
                    // After the mint, the row's extraction and the admit's
                    // verification, before the operation looks at the gate.
                    if step == Step::Verified {
                        disturb(&gate.upgrade().expect("the tenant's gate"));
                        disturbed.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
            let response = post(&crate::router(Arc::clone(&tenant.state))).await;
            assert_eq!(disturbed.load(Ordering::SeqCst), 1, "{name}");
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
            let issued = issued(&response);
            assert!(issued.ticket, "{name}: the request was minted");
            assert_eq!(json(response).await["code"], "path_busy", "{name}");
            let log = tenant.state.gate.test_witness();
            assert_eq!(log.effects(), [], "{name}");
            assert_eq!(log.admissions(), [], "{name}");
            assert_eq!(
                tenant.workspace.recovery_status().generation,
                before,
                "{name}: no rebuild was asked"
            );
        }
    }

    /// The settings guard sits outside the mint: a rebuild it refuses is
    /// issued nothing, asks nothing and records nothing.
    #[tokio::test]
    async fn a_rebuild_the_settings_guard_refuses_is_never_minted() {
        let tenant = tenant(true);
        let before = asked(&tenant.workspace).await;
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.extensions().get::<MintWitness>(), None);
        assert_eq!(tenant.state.gate.test_witness().effects(), []);
        assert_eq!(tenant.workspace.recovery_status().generation, before);
    }

    /// A tenant whose cell is empty answers as it did before the row held a
    /// ticket: the state's own refusal, with no record.
    #[tokio::test]
    async fn a_rebuild_on_an_empty_cell_answers_the_cells_refusal() {
        let state = make_test_state(false);
        let response = post(&crate::router(Arc::clone(&state))).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(issued(&response).ticket);
        assert_eq!(
            json(response).await,
            serde_json::json!({"error": "workspace cell missing outside a reset or import window"})
        );
        assert_eq!(state.gate.test_witness().effects(), []);
    }

    /// What a reset that is refused does to its tenant, as far as it goes
    /// without waiting: the cell's write guard, its first fence's close into
    /// a new generation, the workspace out of the cell and, the reset
    /// refused, back in it, and the gate open again. False where the cell is
    /// held, which a reset waits for.
    fn refused_reset(cell: &WorkspaceCellLock, gate: &PathGate) -> bool {
        let Ok(mut held) = cell.try_write() else {
            return false;
        };
        gate.test_close();
        gate.test_advance_generation();
        let workspace = held.take();
        *held = workspace;
        gate.enable();
        true
    }

    /// A reset that came between a rebuild's last check and its effect, and
    /// put the same workspace back, would leave the effect to reach that
    /// workspace from a request of the generation before. The operation
    /// holds the cell from its last check to the end of its effect, so the
    /// reset does not have the cell there, and the rebuild is queued in the
    /// generation it was minted in.
    #[tokio::test]
    async fn no_reset_comes_between_a_rebuilds_last_check_and_its_effect() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let generation = tenant.state.gate.test_generation();
        let reached = Arc::new(AtomicUsize::new(0));
        let reset = Arc::new(AtomicBool::new(false));
        tenant.state.gate.test_witness().on_step({
            let cell = Arc::clone(&tenant.state.workspace_cell);
            let gate = Arc::downgrade(&tenant.state.gate);
            let (reached, reset) = (Arc::clone(&reached), Arc::clone(&reset));
            move |step: Step| {
                if step == Step::Checked {
                    reached.fetch_add(1, Ordering::SeqCst);
                    let gate = gate.upgrade().expect("the tenant's gate");
                    if refused_reset(&cell, &gate) {
                        reset.store(true, Ordering::SeqCst);
                    }
                }
            }
        });
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert_eq!(
            reached.load(Ordering::SeqCst),
            1,
            "the operation came to its effect once"
        );
        let reset = reset.load(Ordering::SeqCst);
        let rebuilt = tenant.workspace.recovery_status().generation > before;
        let rebuilt_after_reset = reset && rebuilt;
        assert!(
            !rebuilt_after_reset,
            "a rebuild minted in the generation before reached the workspace a reset put back"
        );
        assert!(
            !reset,
            "a reset had the cell between the operation's last check and its effect"
        );
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let issued = issued(&response);
        assert_eq!(
            tenant.state.gate.test_witness().effects(),
            [EffectRecord {
                nonce: issued.nonce,
                generation,
                effect: Effect::Admin {
                    op: OpId::RequestRebuild,
                    setting: "index",
                    value: "rebuild".into(),
                },
            }]
        );
        assert_eq!(tenant.state.gate.test_generation(), generation);
        assert!(rebuilt, "the rebuild was asked in its own generation");
        // The operation is done, and a reset has the cell at once.
        assert!(refused_reset(
            &tenant.state.workspace_cell,
            &tenant.state.gate
        ));
    }

    /// A reset that ran whole between a rebuild's first look at the gate
    /// and its read of the cell, and put the same workspace back: the cell
    /// is free and filled, the gate is open, and only the gate's generation
    /// says the request is of the workspace's life before. The rebuild is
    /// refused, 503 `path_busy` with `Retry-After: 1`, and does not reach
    /// the workspace.
    #[tokio::test]
    async fn a_rebuild_minted_before_a_reset_that_put_the_workspace_back_is_refused() {
        let tenant = tenant(false);
        let before = asked(&tenant.workspace).await;
        let generation = tenant.state.gate.test_generation();
        let reset = Arc::new(AtomicBool::new(false));
        tenant.state.gate.test_witness().on_step({
            let cell = Arc::clone(&tenant.state.workspace_cell);
            let gate = Arc::downgrade(&tenant.state.gate);
            let reset = Arc::clone(&reset);
            move |step: Step| {
                if step == Step::Judged {
                    let gate = gate.upgrade().expect("the tenant's gate");
                    if refused_reset(&cell, &gate) {
                        reset.store(true, Ordering::SeqCst);
                    }
                }
            }
        });
        let response = post(&crate::router(Arc::clone(&tenant.state))).await;
        assert!(
            reset.load(Ordering::SeqCst),
            "the reset ran after the operation's first look at the gate"
        );
        assert_eq!(tenant.state.gate.test_generation(), generation + 1);
        assert!(tenant.state.gate.test_open());
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        assert!(issued(&response).ticket, "the request was minted");
        assert_eq!(json(response).await["code"], "path_busy");
        let log = tenant.state.gate.test_witness();
        assert_eq!(log.effects(), []);
        assert_eq!(log.admissions(), []);
        assert_eq!(
            tenant.workspace.recovery_status().generation,
            before,
            "no rebuild reached the workspace the reset put back"
        );
    }

    /// A request minted before a reset's first fence, whose operation looks
    /// at the cell once the reset holds it and has closed the gate into a
    /// new generation: its sample is stale, and it is told so, 503
    /// `path_busy` with `Retry-After: 1`, the held cell notwithstanding,
    /// whether the reset came before the operation's first look at the gate
    /// or between that look and its read of the cell. A request that meets
    /// the held cell in its own generation, before the reset's fence, is
    /// answered by the cell.
    #[tokio::test]
    async fn a_held_cell_never_hides_a_rebuilds_stale_generation() {
        for (at, fenced) in [
            (Step::Verified, true),
            (Step::Judged, true),
            (Step::Verified, false),
            (Step::Judged, false),
        ] {
            let name = format!("at {at:?}, fenced {fenced}");
            let tenant = tenant(false);
            let before = asked(&tenant.workspace).await;
            let held = Arc::new(Mutex::new(None));
            tenant.state.gate.test_witness().on_step({
                let cell = Arc::clone(&tenant.state.workspace_cell);
                let gate = Arc::downgrade(&tenant.state.gate);
                let held = Arc::clone(&held);
                move |step: Step| {
                    if step != at {
                        return;
                    }
                    // What a reset does first: the cell's write guard, then
                    // its first fence, which closes the gate into a new
                    // generation.
                    let guard = Arc::clone(&cell)
                        .try_write_owned()
                        .expect("the cell is free");
                    if fenced {
                        let gate = gate.upgrade().expect("the tenant's gate");
                        gate.test_close();
                        gate.test_advance_generation();
                    }
                    *held.lock().unwrap() = Some(guard);
                }
            });
            let response = post(&crate::router(Arc::clone(&tenant.state))).await;
            assert!(
                held.lock().unwrap().is_some(),
                "{name}: the reset took the cell after the mint"
            );
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{name}");
            assert!(issued(&response).ticket, "{name}: the request was minted");
            let answer = json(response).await;
            if fenced {
                assert_eq!(answer["code"], "path_busy", "{name}: a stale sample");
            } else {
                assert_eq!(
                    answer,
                    serde_json::json!({"error": crate::error::WORKSPACE_BUSY}),
                    "{name}: a held cell in the request's own generation"
                );
            }
            let log = tenant.state.gate.test_witness();
            assert_eq!(log.effects(), [], "{name}");
            assert_eq!(log.admissions(), [], "{name}");
            assert_eq!(
                tenant.workspace.recovery_status().generation,
                before,
                "{name}: no rebuild was asked"
            );
        }
    }
}

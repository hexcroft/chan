//! Typed operations on a workspace's settings and on the state it derives
//! from its own files. None admits a path at the gate: each checks its admit,
//! takes its snapshot of the cell, and checks the gate's life immediately
//! before its effect.

use super::super::op::{Admit, Admitted, OpRefused, RequestRebuild};
use super::super::TenantWorkspace;

impl TenantWorkspace {
    /// Queue a full rebuild of the workspace's search index and graph with
    /// the indexer of the cell as it is now. The rebuild itself runs in the
    /// background; this answers once it is queued.
    ///
    /// Refused with nothing queued: an admit that is not this tenant's own
    /// for this operation, a cell that is held, empty or being filled again,
    /// and a gate that is closed or has left the generation the admit was
    /// minted in, so a request minted before a reset or an import never
    /// reaches the indexer of the workspace that replaced its own.
    pub(crate) fn op_request_rebuild(&self, admit: Admit<RequestRebuild>) -> Result<(), OpRefused> {
        let Admitted {
            input: (),
            expected,
            #[cfg(test)]
            source,
        } = admit.verify(self)?;
        let (_workspace, indexer) = self.snapshot().map_err(OpRefused::State)?;
        self.open_in(expected)?;
        indexer.request_rebuild();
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{header, Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::Router;
    use chan_workspace::{Workspace, WorkspaceGeneration};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::super::super::endpoint::PostIndexRebuild;
    use super::super::super::witness::{Effect, EffectRecord};
    use super::super::super::Row;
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
    /// mint and the operation: the real handler answers 503 `path_busy` with
    /// `Retry-After: 1`, asks no rebuild and writes no record.
    #[tokio::test]
    async fn a_gate_that_moved_on_after_the_mint_refuses_the_rebuild() {
        for (name, disturb) in [
            (
                "a new generation",
                (|state: &AppState| state.gate.test_advance_generation()) as fn(&AppState),
            ),
            ("a closed gate", |state: &AppState| state.gate.test_close()),
        ] {
            let tenant = tenant(false);
            let before = asked(&tenant.workspace).await;
            let mut assembly = Assembly::new(&tenant.state.workspace, TenantTable::Workspace);
            let router = assembly
                .post(
                    REBUILD,
                    move |row: Row<PostIndexRebuild>, State(state): State<Arc<AppState>>| async move {
                        // After the mint and the row's extraction, before
                        // the handler and its operation.
                        disturb(&state);
                        crate::routes::api_index_rebuild(row, State(state)).await
                    },
                )
                .with_state(Arc::clone(&tenant.state));
            let response = post(&router).await;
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
}

//! Optional code reports. Settings reads the toggle without starting work.
//! Aggregate readers opt in to preparing the shared report and poll progress.

use std::sync::Arc;

use crate::extract::Query;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::error::{err_from, err_state};
use crate::path_gate::op::{Admit, SetReports};
use crate::path_gate::{endpoint, Row};
use crate::routes::run_blocking;
use crate::state::AppState;

#[derive(Debug, Clone, Serialize)]
pub struct ReportsState {
    pub enabled: bool,
}

#[derive(Deserialize, Default)]
pub struct ReportQuery {
    #[serde(default)]
    prepare: bool,
    #[serde(default)]
    retry: bool,
}

/// A plain state read never schedules a scan.
pub async fn api_reports_state(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ReportQuery>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    // A ready check can briefly contend with a watcher counting a file.
    // Keep even that read off the async executor.
    crate::routes::blocking_response("reports state", move || {
        let enabled = match view.reports_enabled() {
            Ok(enabled) => enabled,
            Err(e) => return err_from(&e),
        };
        if !query.prepare {
            return Json(ReportsState { enabled }).into_response();
        }
        let phase = if enabled {
            match state.workspace.prepare_reports(&view, query.retry) {
                Ok(phase) => phase,
                Err(error) => return err_state(&error),
            }
        } else {
            "disabled"
        };
        let (processed, total) = view.report_progress();
        Json(serde_json::json!({
            "enabled": enabled, "state": phase, "processed": processed, "total": total,
        }))
        .into_response()
    })
    .await
}

pub async fn api_reports_enable(
    row: Row<endpoint::PostReportsEnable>,
    State(state): State<Arc<AppState>>,
) -> Response {
    set_reports(state, row.admit(())).await
}

pub async fn api_reports_disable(
    row: Row<endpoint::PostReportsDisable>,
    State(state): State<Arc<AppState>>,
) -> Response {
    set_reports(state, row.admit(())).await
}

/// Run the toggle `admit` is for and answer the state it wrote: on or off
/// is the admit's row's to say, not this function's.
async fn set_reports(state: Arc<AppState>, admit: Admit<SetReports>) -> Response {
    match run_blocking("set reports", move || state.workspace.op_set_reports(admit)).await {
        Ok(Ok(enabled)) => Json(ReportsState { enabled }).into_response(),
        Ok(Err(refused)) => refused.into_response(),
        Err(failed) => failed.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use crate::state::test_support::workspace_app_state;

    struct RouteTestApp {
        _cfg: TempDir,
        _root: TempDir,
        state: Arc<AppState>,
    }

    fn route_test_app() -> RouteTestApp {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();

        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..workspace_app_state(lib, root.path().to_path_buf(), workspace)
        });

        RouteTestApp {
            _cfg: cfg,
            _root: root,
            state,
        }
    }

    async fn fetch_state(router: &axum::Router, auth: bool) -> (StatusCode, serde_json::Value) {
        get(router, "/api/index/reports/state", auth).await
    }

    async fn get(router: &axum::Router, path: &str, auth: bool) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().uri(path);
        if auth {
            req = req.header(header::AUTHORIZATION, "Bearer secret");
        }
        let response = router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn post(router: &axum::Router, path: &str) -> (StatusCode, serde_json::Value) {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn preparing_aggregate_reports_is_opt_in_and_broadcasts_completion() {
        let app = route_test_app();
        std::fs::write(app._root.path().join("sample.rs"), "fn f() {}\n").unwrap();
        let workspace = app.state.workspace.test_workspace().unwrap();
        let mut events = app.state.events_tx.subscribe();
        let router = crate::router(app.state);
        assert_eq!(
            fetch_state(&router, true).await.1,
            serde_json::json!({"enabled":true})
        );
        assert!(!workspace.report_ready());
        let prepare = "/api/index/reports/state?prepare=true";
        let first = get(&router, prepare, true).await.1;
        assert_eq!(first["state"], "building");
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let Ok(event) = events.recv().await else {
                    continue;
                };
                let value: serde_json::Value = serde_json::from_str(&event).unwrap();
                if value["type"] == "report_state" {
                    assert_eq!(value["state"], "ready");
                    break;
                }
            }
        })
        .await
        .expect("report finished");
        let ready = get(&router, prepare, true).await.1;
        assert_eq!(ready["state"], "ready");
        assert_eq!(ready["processed"], 1);
        assert_eq!(ready["total"], 1);
        post(&router, "/api/index/reports/disable").await;
        assert_eq!(get(&router, prepare, true).await.1["state"], "disabled");
        assert!(!workspace.report_ready());
    }

    #[tokio::test]
    async fn reports_state_endpoint_requires_auth() {
        // Parity with the semantic endpoints -
        // /state is read-only but still gated by the bearer
        // token. Anonymous request gets 401.
        let app = route_test_app();
        let router = crate::router(app.state);
        let (status, _) = fetch_state(&router, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn reports_round_trip_state_enable_disable() {
        // Full round-trip - initial state, flip
        // enable, re-check, flip disable, re-check. Mirrors the
        // shape the Settings UI exercises.
        let app = route_test_app();
        let router = crate::router(app.state);

        // Initial state: reports defaults ON.
        let (status, body) = fetch_state(&router, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], true);

        // Disable: flip to false + response carries the new state.
        let (status, body) = post(&router, "/api/index/reports/disable").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], false);

        // Re-check via state: still false after the flip persists.
        let (status, body) = fetch_state(&router, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], false);

        // Enable: flip back + response carries the new state.
        let (status, body) = post(&router, "/api/index/reports/enable").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], true);

        // Re-check via state: still true.
        let (_, body) = fetch_state(&router, true).await;
        assert_eq!(body["enabled"], true);
    }

    #[tokio::test]
    async fn reports_disable_is_idempotent_when_already_off() {
        // chan-workspace's set_reports_enabled(false)
        // on an already-off workspace is a no-op + returns Ok. The
        // route must surface 200 + the current state, not error. Reports
        // default ON, so the first disable turns it off;
        // the SECOND disable is the already-off idempotent case under test.
        let app = route_test_app();
        let router = crate::router(app.state);
        let (status, body) = post(&router, "/api/index/reports/disable").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], false);
        // Already off: disable again is the no-op that must still 200 + false.
        let (status, body) = post(&router, "/api/index/reports/disable").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], false);
    }
}

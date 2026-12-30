//! Per-file / per-prefix / per-directory code report (chan-report).
//!
//! Surfaces the rolled-up chan-report data the file inspector renders
//! alongside size / mtime. Three read-only endpoints, all auth-gated
//! by the standard middleware:
//!
//!   - `GET /api/report/file?path=<rel>` returns the single
//!     `FileStats` row for one file. An excluded, unrecognized, missing
//!     or disabled file report yields a 404 without preparing a scan.
//!     `GET /api/report/file?path=<rel>&stream=1` returns NDJSON:
//!     `meta`, then `report` or `missing`, then `done`. Late failures
//!     are `error` events.
//!   - `GET /api/report/prefix?path=<rel>` returns the per-directory
//!     roll-up: totals, by_language, cocomo. Walks the file map every
//!     call (O(N) over the matching prefix). Use this when the caller
//!     wants prefix-string semantics (e.g. "everything starting with
//!     'src/lib'", including the file `src/lib.rs` itself if it
//!     exists). The per-file `files` array is dropped from the
//!     response since directories can fan out to thousands of rows;
//!     the inspector only needs the summary. Empty `path` means the
//!     entire workspace.
//!   - `GET /api/report/dir?path=<rel>` returns the same shape as
//!     `prefix`, but reads from the O(1) maintained directory
//!     aggregation cache. Strict directory semantics: only files
//!     under the directory contribute (a file named identically to
//!     a directory would not). Empty `path` is the workspace root.
//!     Responds 404 when no tracked file lives at or under `path`.
//!     This is the endpoint the directory inspector consumes per-click
//!     without re-walking the file map.
//!
//! File reads count one path. Aggregates require a complete report.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chan_workspace::{CocomoSummary, ReportFileStats, ReportLanguageStats, ReportTotals};
use serde::{Deserialize, Serialize};

use crate::error::{err, err_code, err_from, err_state, refused_read};
use crate::extract::Query;
use crate::path_gate::read::{ReportScope, WorkspaceReadView};
use crate::routes::blocking_response;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct ReportPathParams {
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
pub struct ReportFileParams {
    #[serde(default)]
    path: String,
    #[serde(default)]
    stream: Option<String>,
}

#[derive(Serialize)]
pub struct PrefixReport {
    totals: ReportTotals,
    by_language: Vec<ReportLanguageStats>,
    cocomo: CocomoSummary,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ReportFileStreamEvent<'a> {
    Meta { path: &'a str },
    Report { stats: ReportFileStats },
    Missing,
    Done,
    Error { error: String },
}

enum ReportFileStreamMessage {
    Data(Bytes),
    Error(chan_workspace::ChanError),
}

fn query_flag(value: &Option<String>) -> bool {
    matches!(
        value.as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON")
    )
}

fn ndjson_bytes(event: &ReportFileStreamEvent<'_>) -> Result<Bytes, serde_json::Error> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    Ok(Bytes::from(line))
}

fn ndjson_error_bytes(error: String) -> Bytes {
    match ndjson_bytes(&ReportFileStreamEvent::Error { error }) {
        Ok(bytes) => bytes,
        Err(e) => Bytes::from(format!(
            "{{\"type\":\"error\",\"error\":\"failed to encode report stream error: {e}\"}}\n"
        )),
    }
}

fn emit_report_file_event<F>(
    emit: &mut F,
    event: ReportFileStreamEvent<'_>,
) -> chan_workspace::Result<bool>
where
    F: FnMut(Bytes) -> bool,
{
    let bytes = ndjson_bytes(&event).map_err(|e| {
        chan_workspace::ChanError::Io(format!("failed to encode report stream event: {e}"))
    })?;
    Ok(emit(bytes))
}

fn stream_report_file_sync<F>(
    view: &WorkspaceReadView,
    path: &str,
    mut emit: F,
) -> chan_workspace::Result<()>
where
    F: FnMut(Bytes) -> bool,
{
    if !emit_report_file_event(&mut emit, ReportFileStreamEvent::Meta { path })? {
        return Ok(());
    }

    let stats = view.file_report(path)?;
    match stats {
        Some(stats) => {
            if !emit_report_file_event(&mut emit, ReportFileStreamEvent::Report { stats })? {
                return Ok(());
            }
        }
        None => {
            if !emit_report_file_event(&mut emit, ReportFileStreamEvent::Missing)? {
                return Ok(());
            }
        }
    }

    emit_report_file_event(&mut emit, ReportFileStreamEvent::Done)?;
    Ok(())
}

/// Per-file report row. 404 when the file has no report. An empty
/// `path` is rejected with 400 since the file endpoint is path-keyed
/// (use `/api/report/prefix` with an empty path for the whole-workspace
/// roll-up).
pub async fn api_report_file(
    State(state): State<Arc<AppState>>,
    Query(p): Query<ReportFileParams>,
) -> Response {
    if p.path.trim().is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "file report path is required".into(),
        );
    }
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    if query_flag(&p.stream) {
        return stream_report_file_response(state.bulk_transfer.stall_signal(), view, p.path).await;
    }
    blocking_response("report file", move || {
        let report = match view.file_report(&p.path) {
            Ok(r) => r,
            Err(e) => return err_from(&e),
        };
        match report {
            Some(stats) => Json(stats).into_response(),
            None => err_code(
                StatusCode::NOT_FOUND,
                "file report not found".into(),
                "report_not_found",
                serde_json::json!({}),
            ),
        }
    })
    .await
}

async fn stream_report_file_response(
    signal: crate::bulk_transfer::BulkCancel,
    view: WorkspaceReadView,
    path: String,
) -> Response {
    let mut bridge = crate::stream_bridge::StreamBridge::spawn(signal, move |frames| {
        let result = stream_report_file_sync(&view, &path, |bytes| {
            frames.send(ReportFileStreamMessage::Data(bytes))
        });
        if let Err(e) = result {
            frames.send(ReportFileStreamMessage::Error(e));
        }
    });

    let first = match bridge.first().await {
        Some(ReportFileStreamMessage::Data(bytes)) => bytes,
        Some(ReportFileStreamMessage::Error(e)) => return err_from(&e),
        None => {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "report stream ended before metadata".into(),
            )
        }
    };
    let body = bridge.into_body(first, |message| match message {
        ReportFileStreamMessage::Data(bytes) => bytes,
        ReportFileStreamMessage::Error(e) => ndjson_error_bytes(e.to_string()),
    });
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

/// Directory roll-up: totals + per-language + COCOMO. The per-file
/// `files` array is dropped since directories can fan out to thousands of
/// rows and the inspector renders only the summary. Empty `path`
/// returns the whole-workspace roll-up.
pub async fn api_report_prefix(
    State(state): State<Arc<AppState>>,
    Query(p): Query<ReportPathParams>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    blocking_response("report prefix", move || {
        if matches!(view.reports_enabled(), Ok(false)) {
            return err(StatusCode::CONFLICT, "Code reports are disabled".into());
        }
        let scope = if p.path.is_empty() {
            ReportScope::Whole
        } else {
            ReportScope::Prefix(&p.path)
        };
        let report = match state.workspace.maintained_report(&view, scope, None) {
            Ok(Some(r)) => r,
            // Only a directory scope can find no report.
            Ok(None) => {
                return err_code(
                    StatusCode::NOT_FOUND,
                    "prefix report not found".into(),
                    "report_not_found",
                    serde_json::json!({}),
                )
            }
            Err(refused) => return refused_read(&refused),
        };
        Json(PrefixReport {
            totals: report.totals,
            by_language: report.by_language,
            cocomo: report.cocomo,
        })
        .into_response()
    })
    .await
}

/// Per-directory roll-up via the maintained O(1) cache. Same
/// response shape as `api_report_prefix` but reads from the cache
/// instead of walking the file map. 404 when the directory has no
/// tracked files. Empty `path` returns the workspace root.
pub async fn api_report_dir(
    State(state): State<Arc<AppState>>,
    Query(p): Query<ReportPathParams>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    blocking_response("report dir", move || {
        if matches!(view.reports_enabled(), Ok(false)) {
            return err(StatusCode::CONFLICT, "Code reports are disabled".into());
        }
        let report = match state
            .workspace
            .maintained_report(&view, ReportScope::Dir(&p.path), None)
        {
            Ok(Some(r)) => r,
            Ok(None) => {
                return err_code(
                    StatusCode::NOT_FOUND,
                    "directory report not found".into(),
                    "report_not_found",
                    serde_json::json!({}),
                )
            }
            Err(refused) => return refused_read(&refused),
        };
        Json(PrefixReport {
            totals: report.totals,
            by_language: report.by_language,
            cocomo: report.cocomo,
        })
        .into_response()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report_workspace() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        chan_workspace::Library,
        Arc<chan_workspace::Workspace>,
    ) {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        (cfg, root, lib, workspace)
    }

    /// A fresh workspace and a view of it from a tenant of its own.
    fn open_workspace() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<chan_workspace::Workspace>,
        WorkspaceReadView,
    ) {
        let (cfg, root, lib, workspace) = report_workspace();
        let view = crate::path_gate::TenantWorkspace::test_over(lib, Arc::clone(&workspace))
            .read_view()
            .unwrap();
        (cfg, root, workspace, view)
    }

    #[tokio::test]
    async fn a_report_read_admits_no_path() {
        use tower::ServiceExt;

        let (_cfg, root, library, workspace) = report_workspace();
        workspace.write_text("main.rs", "fn main() {}\n").unwrap();
        let state = Arc::new(crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            Arc::clone(&workspace),
        ));
        let response = crate::router(Arc::clone(&state))
            .oneshot(
                axum::http::Request::get("/api/report/dir")
                    .body(axum::body::Body::empty())
                    .expect("report request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(report["totals"]["files"], 1, "{report}");
        assert_eq!(report["totals"]["code"], 1, "{report}");
        assert!(workspace.report_ready());
        let log = state.workspace.test_gate().test_witness();
        assert_eq!(log.admissions(), []);
        assert_eq!(log.effects(), []);
    }

    fn event_types(lines: &[Bytes]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_slice(line).unwrap();
                value
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn report_file_stream_emits_meta_report_done() {
        let (_cfg, _root, workspace, view) = open_workspace();
        workspace.write_text("CHANGELOG.md", "# Changes\n").unwrap();

        let mut lines = Vec::new();
        stream_report_file_sync(&view, "CHANGELOG.md", |bytes| {
            lines.push(bytes);
            true
        })
        .unwrap();

        let types = event_types(&lines);
        assert_eq!(types.first().map(String::as_str), Some("meta"));
        assert!(types.iter().any(|t| t == "report"), "got {types:?}");
        assert_eq!(types.last().map(String::as_str), Some("done"));
    }

    /// The report stream is three frames at most, so it fits the channel
    /// and an unread client never parks its producer. The pin is that it
    /// keeps freeing its pool thread and completes under the shared bridge.
    #[test]
    fn unread_report_stream_frees_its_pool_thread_and_completes() {
        let (_cfg, _root, workspace, view) = open_workspace();
        workspace.write_text("CHANGELOG.md", "# Changes\n").unwrap();
        let mut frames = 0;
        stream_report_file_sync(&view, "CHANGELOG.md", |_| {
            frames += 1;
            true
        })
        .unwrap();
        assert!(
            frames <= crate::stream_bridge::BRIDGE_CAPACITY + 1,
            "the report stream fits the channel, got {frames} frames"
        );
        let (_lane, bulk) = crate::bulk_transfer::test_support::isolated_tenant();
        let bulk = bulk.with_stall_timeout(std::time::Duration::from_millis(25));
        let body = crate::stream_bridge::test_support::assert_unread_stream_frees_its_pool_thread(
            "report stream",
            || stream_report_file_response(bulk.stall_signal(), view, "CHANGELOG.md".into()),
        )
        .expect("a stream that fits the channel completes without a stall");
        let lines: Vec<Bytes> = body
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(Bytes::copy_from_slice)
            .collect();
        let types = event_types(&lines);
        assert_eq!(types.first().map(String::as_str), Some("meta"));
        assert_eq!(types.last().map(String::as_str), Some("done"));
    }
}

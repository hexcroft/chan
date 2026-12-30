//! `/api/workspace` - workspace metadata + the cloud-workspaces detection helper.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::preferences::{preferences_view, PreferencesView};
use crate::error::{err, err_state};
use crate::path_gate::read::{ReadRefused, WorkspaceReadView, WorkspaceWarning};
use crate::routes::{blocking_response, run_blocking};
use crate::state::AppState;

#[derive(Serialize)]
struct WorkspaceInfo {
    /// Workspace root rendered with the platform's path spelling and lossy UTF-8 conversion. The response includes the registered path without redaction.
    root: String,
    /// Path-derived label for compact UI surfaces. It is not stored
    /// in the registry and cannot be edited through `/api/workspace`.
    label: Option<String>,
    /// Stable metadata storage key under `~/.chan/workspaces/`.
    metadata_key: Option<String>,
    /// Per-device preferences view. The frontend uses this to seed
    /// the editor (fonts, theme, line spacing) without a follow-up
    /// /api/config round-trip. Same shape as
    /// `GlobalConfig.preferences`; assembled by joining EditorPrefs
    /// and ServerConfig.
    preferences: PreferencesView,
    /// Non-fatal workspace boot warnings. Empty on healthy workspaces.
    warnings: Vec<WorkspaceWarning>,
}

pub async fn api_get_workspace(State(state): State<Arc<AppState>>) -> Response {
    workspace_info_response(state, "workspace info").await
}

async fn workspace_info_response(state: Arc<AppState>, label: &'static str) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking(label, move || workspace_info(&state, &view)).await;
    match result {
        Ok(Ok(info)) => Json(info).into_response(),
        Ok(Err(ReadRefused::Stale(error))) => err_state(&error),
        Ok(Err(ReadRefused::Failed(message))) => err(StatusCode::INTERNAL_SERVER_ERROR, message),
        Err(failed) => failed.into_response(),
    }
}

/// `GET /api/workspace/bootstrap` - the structural spine the SPA renders
/// before any index / report job runs. Stat-only filtered walk of the
/// workspace root: immediate files + directories, each directory carrying
/// its recursive subtree file count and byte total, plus the
/// whole-workspace aggregate. Deeper levels load lazily via the existing
/// `/api/fs?dir=` path on File Browser expand / Graph depth.
///
/// Runs on the blocking pool: the walk is synchronous filesystem I/O
/// and must not block the async runtime (a large workspace is a non-
/// trivial stat sweep).
pub async fn api_workspace_bootstrap(State(state): State<Arc<AppState>>) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    match run_blocking("bootstrap", move || view.bootstrap()).await {
        Ok(Ok(tree)) => Json(tree).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(failed) => failed.into_response(),
    }
}

#[derive(Serialize)]
struct CloudDriveJson {
    provider: String,
    provider_root: String,
    suggested_root: String,
}

pub async fn api_cloud_workspaces() -> Response {
    // `detected_cloud_drives` reports the Dropbox, iCloud Drive and Google
    // Drive folders it finds on this machine. Over the tunnel the gateway
    // admits only this devserver's owner and its grantees, and a grant is
    // one shell-equivalent authority over the whole devserver
    // (`gateway/migrations/0014_drop_devserver_grant_roles.sql`). This tenant
    // serves a grantee terminals too, so the paths show a grantee nothing a
    // shell here could not list.
    blocking_response("cloud workspaces", move || {
        let out: Vec<CloudDriveJson> = chan_workspace::paths::detected_cloud_drives()
            .into_iter()
            .map(|c| CloudDriveJson {
                provider: c.provider,
                provider_root: c.provider_root.to_string_lossy().into_owned(),
                suggested_root: c.suggested_root.to_string_lossy().into_owned(),
            })
            .collect();
        Json(out).into_response()
    })
    .await
}

/// Build a `WorkspaceInfo` from current registry state. A view that is no
/// longer the cell's own by the time one of its reads has run is the
/// refusal; a preferences view that cannot be built is the failure.
fn workspace_info(
    state: &AppState,
    view: &WorkspaceReadView,
) -> Result<WorkspaceInfo, ReadRefused<String>> {
    let entry = state
        .workspace
        .workspace_entry(view)
        .map_err(ReadRefused::Stale)?;
    Ok(WorkspaceInfo {
        root: entry.root,
        label: entry.label,
        metadata_key: entry.metadata_key,
        preferences: preferences_view(state).map_err(|e| ReadRefused::Failed(e.to_string()))?,
        warnings: view
            .workspace_warnings()
            .map_err(ReadRefused::Stale)?
            .into_iter()
            .chain(view.recovery_warnings().map_err(ReadRefused::Stale)?)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use crate::path_gate::collab_sessions::{DraftCause, RecoveryNotice};
    use crate::path_gate::read::WorkspaceWarning;
    use crate::path_gate::TenantWorkspace;
    use crate::routes::files::FileRoot;

    /// The draft store warnings of a bare `workspace`, a row of `library`,
    /// read through a view of a tenant of its own.
    fn workspace_warnings(
        library: chan_workspace::Library,
        workspace: &std::sync::Arc<chan_workspace::Workspace>,
    ) -> Vec<WorkspaceWarning> {
        TenantWorkspace::test_over(library, workspace.clone())
            .read_view()
            .unwrap()
            .workspace_warnings()
            .unwrap()
    }

    /// The warnings a page reads from `GET /api/workspace` include what the
    /// open-time loads of both registries recovered as a conflict or a
    /// draft, while each draft is there.
    #[tokio::test]
    async fn recoveries_that_became_a_conflict_or_a_draft_are_warnings() {
        use tower::ServiceExt;
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for name in ["recovered-gone-b.md", "recovered-gone-c"] {
            workspace.create_draft(name, "draft.md", "kept").unwrap();
        }
        let id_b = workspace.draft_id("recovered-gone-b.md").unwrap();
        let id_c = workspace.draft_id("recovered-gone-c").unwrap();
        let state = std::sync::Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        state
            .workspace
            .test_docs()
            .test_note_recovery(RecoveryNotice::Conflict {
                path: "a.md".into(),
            });
        state
            .workspace
            .test_docs()
            .test_note_recovery(RecoveryNotice::Draft {
                path: "gone/b.md".into(),
                draft: "recovered-gone-b.md".into(),
                draft_id: id_b,
                cause: DraftCause::Recovery,
            });
        state
            .workspace
            .test_scenes()
            .test_note_recovery(RecoveryNotice::Draft {
                path: "gone/c.excalidraw".into(),
                draft: "recovered-gone-c".into(),
                draft_id: id_c,
                cause: DraftCause::Recovery,
            });
        let response = crate::router(state.clone())
            .oneshot(
                axum::http::Request::get("/api/workspace")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let shapes: Vec<_> = info["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| {
                (
                    warning["kind"].as_str().unwrap().to_string(),
                    warning["path"].as_str().unwrap().to_string(),
                    warning["source"]["root"].clone(),
                    warning["source"]["path"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let root_of = |root: FileRoot| serde_json::to_value(root).unwrap();
        assert_eq!(
            shapes,
            vec![
                (
                    "recovered_conflict".to_string(),
                    "a.md".to_string(),
                    root_of(FileRoot::Workspace),
                    "a.md".to_string()
                ),
                (
                    "recovered_draft".to_string(),
                    "gone/b.md".to_string(),
                    root_of(FileRoot::Draft),
                    "recovered-gone-b.md".to_string()
                ),
                (
                    "recovered_draft".to_string(),
                    "gone/c.excalidraw".to_string(),
                    root_of(FileRoot::Draft),
                    "recovered-gone-c".to_string()
                ),
            ],
            "{info}"
        );
        let view = state.workspace.read_view().unwrap();
        let warnings = view.recovery_warnings().unwrap();
        assert!(warnings[1].message.contains("gone/b.md"));
    }

    /// A draft's warning says what kept its text: a recovered text whose
    /// file is gone, or the text resolving a conflict replaced. Either way
    /// it is a `recovered_draft` warning at the path, whose source and name
    /// are the draft's.
    #[tokio::test]
    async fn a_drafts_warning_says_what_kept_its_text() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        for name in ["recovered-a.md", "recovered-b.md"] {
            workspace.create_draft(name, "draft.md", "kept").unwrap();
        }
        let id_a = workspace.draft_id("recovered-a.md").unwrap();
        let id_b = workspace.draft_id("recovered-b.md").unwrap();
        let state = std::sync::Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        for (path, draft, draft_id, cause) in [
            ("a.md", "recovered-a.md", &id_a, DraftCause::Recovery),
            ("b.md", "recovered-b.md", &id_b, DraftCause::Resolution),
        ] {
            state
                .workspace
                .test_docs()
                .test_note_recovery(RecoveryNotice::Draft {
                    path: path.into(),
                    draft: draft.into(),
                    draft_id: draft_id.clone(),
                    cause,
                });
        }
        let view = state.workspace.read_view().unwrap();
        let shapes: Vec<_> = view
            .recovery_warnings()
            .unwrap()
            .into_iter()
            .map(|warning| {
                (
                    warning.kind,
                    warning.path,
                    warning.message,
                    warning
                        .source
                        .map(|source| (source.root, source.path, source.draft_id)),
                    warning.draft_name,
                )
            })
            .collect();
        let draft_source =
            |name: &str, id: &str| Some((FileRoot::Draft, name.to_string(), Some(id.to_string())));
        assert_eq!(
            shapes,
            vec![
                (
                    "recovered_draft",
                    "a.md".to_string(),
                    "unsaved text of a.md recovered after a restart was kept as this draft, \
                     because the file is gone"
                        .to_string(),
                    draft_source("recovered-a.md", &id_a),
                    Some("recovered-a.md".to_string()),
                ),
                (
                    "recovered_draft",
                    "b.md".to_string(),
                    "the text of b.md that resolving its conflict replaced was kept as this \
                     draft"
                        .to_string(),
                    draft_source("recovered-b.md", &id_b),
                    Some("recovered-b.md".to_string()),
                ),
            ],
            "(kind, path, message, source, draft name) of a recovered text's draft and of a \
             resolution's"
        );
    }

    #[test]
    fn workspace_warnings_report_broken_drafts() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        let draft = workspace.create_draft_dir("untitled-1").unwrap();
        // A subdirectory with no root-level file: nothing for the tab to
        // open, so the draft is broken.
        std::fs::create_dir_all(draft.abs.join("media")).unwrap();
        std::fs::write(draft.abs.join("media/pasted.png"), [1, 2, 3]).unwrap();

        let warnings = workspace_warnings(lib, &workspace);

        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, "broken_draft");
        assert_eq!(
            warnings[0].path,
            workspace.drafts_dir().join("untitled-1").to_string_lossy()
        );
        assert_eq!(warnings[0].message, "draft has no primary file");
        let source = warnings[0].source.as_ref().unwrap();
        assert_eq!(source.root, FileRoot::Draft);
        assert_eq!(source.path, "untitled-1");
        assert_eq!(
            source.draft_id,
            Some(workspace.draft_id("untitled-1").unwrap())
        );
    }

    #[cfg(unix)]
    #[test]
    fn workspace_warnings_do_not_offer_discard_for_stray_entries() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace.create_draft_dir("untitled").unwrap();
        std::fs::write(workspace.drafts_dir().join("stray"), "not a draft").unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.drafts_dir().join("alias")).unwrap();

        let warnings = workspace_warnings(lib, &workspace);
        for name in ["alias", "stray"] {
            let warning = warnings
                .iter()
                .find(|warning| warning.path.ends_with(name))
                .unwrap();
            assert_eq!(warning.kind, "broken_draft");
            assert!(warning.source.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn workspace_warnings_report_refused_store_separately() {
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let first = lib.open_workspace(root.path()).unwrap();
        let sidecar = first.drafts_dir().to_path_buf();
        drop(first);
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.path(), &sidecar).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();

        let warnings = workspace_warnings(lib, &workspace);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, "draft_preflight_failed");
        let canonical_sidecar = sidecar
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join("Drafts");
        assert_eq!(warnings[0].path, canonical_sidecar.to_string_lossy());
        assert!(warnings[0].message.contains("draft store unavailable"));
        assert!(warnings[0].source.is_none());
    }

    /// A recovery warning lasts while what it tells of is there: a recovered
    /// draft's warning ends once the draft is gone, and a set-aside copy that
    /// cannot be looked at, as under a folder that cannot be searched, keeps
    /// its warning, since it is not known gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovered_drafts_warning_ends_with_its_draft() {
        use std::os::unix::fs::PermissionsExt;
        use tower::ServiceExt;
        let cfg = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace
            .create_draft("recovered-a.md", "a.md", "kept text")
            .unwrap();
        let draft_id = workspace.draft_id("recovered-a.md").unwrap();
        let drafts = workspace.drafts_dir().to_path_buf();
        let state = std::sync::Arc::new(crate::state::test_support::workspace_app_state(
            lib,
            root.path().to_path_buf(),
            workspace,
        ));
        state
            .workspace
            .test_docs()
            .test_note_recovery(RecoveryNotice::Draft {
                path: "a.md".into(),
                draft: "recovered-a.md".into(),
                draft_id,
                cause: DraftCause::Recovery,
            });
        let sealed = cfg.path().join("sealed");
        std::fs::create_dir(&sealed).unwrap();
        std::fs::write(sealed.join("b.md.json"), "{}").unwrap();
        state
            .workspace
            .test_docs()
            .test_note_recovery(RecoveryNotice::Unusable {
                path: "b.md".into(),
                record: sealed.join("b.md.json").to_string_lossy().into_owned(),
                reason: "not a record".into(),
            });
        let warned = || {
            let state = state.clone();
            async move {
                let response = crate::router(state)
                    .oneshot(
                        axum::http::Request::get("/api/workspace")
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
                info["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|warning| {
                        (
                            warning["kind"].as_str().unwrap().to_string(),
                            warning["path"].as_str().unwrap().to_string(),
                        )
                    })
                    .collect::<Vec<_>>()
            }
        };
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let with_the_draft = warned().await;
        std::fs::remove_dir_all(drafts.join("recovered-a.md")).unwrap();
        let without_it = warned().await;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        let both = vec![
            ("recovered_draft".to_string(), "a.md".to_string()),
            ("unusable_recovery".to_string(), "b.md".to_string()),
        ];
        assert_eq!(
            (with_the_draft, without_it),
            (both.clone(), both[1..].to_vec()),
            "(the warnings with the draft there, once it is gone)"
        );
    }
}

//! The tenant's assembly and its router. The children build the tenant
//! (`tenant`), hold the host's handle on its workspace cell (`cell`) and
//! make its MCP server factory ([`McpServerFactory`]); this file holds the
//! router.
//!
//! The tenant's router is the one place a tenant's routes are registered.
//!
//! [`tenant_router`] picks the route table and the builder of the tenant's
//! kind and runs the builder over a fresh assembly
//! ([`Assembly`]), so every route a tenant serves was looked up in its table
//! and sits under the mint bound to its row. The builders name paths and
//! handlers, merge the one-route routers the assembly answers into their
//! lanes, and place the lane and per-route layers: the bearer check
//! outermost, a lane's guard around its routes, a route's own layers, and
//! the mint innermost.

mod cell;
#[cfg(test)]
mod cell_tests;
mod mcp;
mod tenant;

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::Router;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

pub(crate) use self::mcp::McpServerFactory;
pub use self::tenant::serve;
pub(crate) use self::tenant::AppArtifacts;
use self::tenant::TenantKind;
#[cfg(test)]
pub(crate) use self::tenant::{
    build_app, build_terminal_app, test_into_tenant_artifacts, test_standalone_files_supported,
};
pub use super::doc_sessions::recovery::settle_recovery_records;
use super::http::Assembly;
use crate::auth::auth_middleware;
use crate::extensions;
use crate::route_authority::TenantTable;
use crate::routes::{
    api_backlinks, api_build_info, api_cloud_workspaces, api_create_diagram, api_create_draft,
    api_create_file, api_create_terminal, api_delete_file, api_delete_session, api_delete_terminal,
    api_discard_draft, api_doc_sync, api_doc_ws, api_draft_terminal_paths, api_excluded_dirs_get,
    api_excluded_dirs_put, api_extensions, api_fs_graph, api_fs_transfer, api_get_config,
    api_get_contacts, api_get_mentions, api_get_session, api_get_workspace, api_graph,
    api_headings, api_health, api_index_rebuild, api_index_status, api_indexing_state,
    api_inspect_draft, api_inspector, api_language_graph, api_link_targets, api_links,
    api_list_drafts, api_list_files, api_list_sessions, api_list_windows, api_metadata_export,
    api_metadata_import, api_move, api_open, api_patch_config, api_post_attachment,
    api_post_contacts_import, api_preflight, api_preflight_decision, api_promote_draft,
    api_put_session, api_read_file, api_report_dir, api_report_file, api_report_prefix,
    api_reports_disable, api_reports_enable, api_reports_state, api_resolve_link,
    api_resolve_session_conflict, api_restart_terminal, api_scene_ws, api_screensaver_clear_pin,
    api_screensaver_patch, api_screensaver_set_pin, api_screensaver_state, api_screensaver_verify,
    api_search_content, api_search_files, api_search_workspace, api_session_handover_reply,
    api_set_terminal_broadcast, api_storage_reset, api_survey_reply, api_team_config_read,
    api_team_config_write, api_terminal_next_name, api_terminal_shells, api_terminal_tmux_request,
    api_terminal_ws, api_terminals_roster, api_upload_file, api_vnc_ws, api_window_reply,
    api_workspace_bootstrap, api_write_file, extension_response_policy, proxy_extension,
    proxy_extension_root, ws_upgrade,
};
#[cfg(feature = "embeddings")]
use crate::routes::{
    api_semantic_disable, api_semantic_download, api_semantic_enable, api_semantic_model_patch,
    api_semantic_models, api_semantic_state,
};
use crate::state::AppState;
use crate::static_assets::serve_static;
use crate::{redacted_request_span, tunnel_guard, DOC_SYNC_BODY_LIMIT, FS_CREATE_BODY_LIMIT};

/// What [`HostedAdapter::new`](super::hosted_text::HostedAdapter::new)
/// takes. Its field is private to this module, so only the host and its
/// children make one: a hosted adapter mints admits of the hosted source, and
/// the tenant's MCP server factory ([`McpServerFactory`]) is the one place
/// that builds it.
pub(in crate::path_gate) struct HostedAdapterToken(());

/// The router of the tenant `state` belongs to, of the kind `kind` names:
/// the one constructor of a tenant's routes.
fn tenant_router(state: &Arc<AppState>, kind: &TenantKind) -> Router {
    match kind {
        TenantKind::Workspace {
            extension_catalog, ..
        } => workspace_router(state, Arc::clone(extension_catalog)),
        TenantKind::Terminal { .. } => terminal_router(state),
    }
}

/// A workspace tenant's router over [`TenantTable::Workspace`].
fn workspace_router(
    state: &Arc<AppState>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
) -> Router {
    let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
    let router = workspace_routes(&mut assembly, state, extension_catalog);
    finished(assembly, router)
}

/// A terminal tenant's router over [`TenantTable::Terminal`].
fn terminal_router(state: &Arc<AppState>) -> Router {
    let mut assembly = Assembly::new(&state.workspace, TenantTable::Terminal);
    let router = terminal_routes(&mut assembly, state);
    finished(assembly, router)
}

/// `router` once its builder has run: a row of the table that no
/// registration produced is logged, and the table tests fail on it.
fn finished(assembly: Assembly, router: Router) -> Router {
    for (verb, path) in assembly.finish() {
        tracing::error!(?verb, path, "route table row with no registered route");
    }
    router
}

/// The workspace tenant's router as a test builds it.
#[cfg(test)]
pub(crate) fn test_workspace_router(
    state: &Arc<AppState>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
) -> Router {
    workspace_router(state, extension_catalog)
}

/// The terminal tenant's router as a test builds it.
#[cfg(test)]
pub(crate) fn test_terminal_router(state: &Arc<AppState>) -> Router {
    terminal_router(state)
}

/// The routes of a workspace tenant.
fn workspace_routes(
    asm: &mut Assembly,
    state: &Arc<AppState>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
) -> Router {
    let extension_tenant = extensions::ExtensionTenantContext {
        scope: state.instance_id.clone(),
        shutdown_rx: state.shutdown_rx.clone(),
    };
    // ---- Settings-write gate ----------------------------------------
    //
    // Refused with 403 by `tunnel_guard::settings_guard` on a
    // `--no-settings` serve (kiosk / shared workstation). Reads of the
    // same areas stay open via the main router below; the SPA can still
    // populate values in view mode. The middleware runs as a route_layer
    // on this sub-router so it fires before the JSON / query extractors
    // and a malformed body cannot leak the request schema via 422.
    let settings_writes = Router::new()
        .merge(asm.patch("/api/config", api_patch_config))
        .merge(asm.post("/api/storage/reset", api_storage_reset))
        .merge(asm.post("/api/index/rebuild", api_index_rebuild));
    // Per-workspace semantic-search write endpoints. Same
    // settings-gated lane as `/api/index/rebuild` since flipping
    // the workspace's `semantic_enabled` is a settings change and the
    // download path mutates the per-machine model cache.
    #[cfg(feature = "embeddings")]
    let settings_writes = settings_writes
        .merge(asm.post("/api/index/semantic/enable", api_semantic_enable))
        .merge(asm.post("/api/index/semantic/disable", api_semantic_disable))
        .merge(asm.post("/api/index/semantic/download", api_semantic_download))
        .merge(asm.patch("/api/index/semantic/model", api_semantic_model_patch));
    // Reports feature toggle endpoints. Mirror the
    // semantic shape but NOT gated on `embeddings`; reports are
    // part of the BM25-only baseline. Settings-writes lane because
    // flipping the toggle is a settings change.
    let settings_writes = settings_writes
        .merge(asm.post("/api/index/reports/enable", api_reports_enable))
        .merge(asm.post("/api/index/reports/disable", api_reports_disable));
    // Screensaver overlay state + PIN endpoints.
    // PATCH/state, POST/pin, DELETE/pin land in settings-writes.
    // POST/verify is a read-side action (checks the stored hash)
    // so it stays in the unrestricted lane below; non-owners
    // can still trigger the verify path to dismiss the overlay.
    let settings_writes = settings_writes
        .merge(asm.patch("/api/screensaver/state", api_screensaver_patch))
        .merge(asm.post("/api/screensaver/pin", api_screensaver_set_pin))
        .merge(asm.delete("/api/screensaver/pin", api_screensaver_clear_pin));
    let settings_writes =
        settings_writes.merge(asm.post("/api/metadata/export", api_metadata_export));
    let settings_writes = settings_writes.merge(
        asm.post("/api/metadata/import", api_metadata_import)
            .route_layer(DefaultBodyLimit::max(256 * 1024 * 1024)),
    );
    // Before the gate, so the settings gate answers a wrong method first.
    let settings_writes =
        settings_writes.method_not_allowed_fallback(crate::error::method_not_allowed);
    let settings_writes = settings_writes.route_layer(middleware::from_fn_with_state(
        state.clone(),
        tunnel_guard::settings_guard,
    ));

    // ---- Open routes ------------------------------------------------
    //
    // Everything not in the gated sub-router above: read-only
    // endpoints, workspace-content writes (allowed in tunnel mode by
    // design), and per-window session storage.
    let api =
        Router::new()
            .merge(asm.get("/api/workspace", api_get_workspace))
            .merge(asm.get("/api/workspace/bootstrap", api_workspace_bootstrap))
            .merge(asm.get("/api/cloud-workspaces", api_cloud_workspaces))
            .merge(asm.get("/api/fs", api_list_files))
            .merge(
                asm.post("/api/fs", api_create_file)
                    .route_layer(DefaultBodyLimit::max(FS_CREATE_BODY_LIMIT)),
            )
            .merge(
                asm.post("/api/fs/upload", api_upload_file)
                    .route_layer(DefaultBodyLimit::disable()),
            )
            .merge(asm.post(
                "/api/transfers/cancel",
                crate::routes::transfer::api_cancel_transfer,
            ))
            // Draft files live in a sidecar root and need a tagged root and
            // lifetime ID for file reads and writes.
            .merge(asm.get("/api/drafts", api_list_drafts))
            .merge(asm.post("/api/drafts/new", api_create_draft))
            .merge(asm.post("/api/diagrams/new", api_create_diagram))
            .merge(asm.post("/api/drafts/inspect", api_inspect_draft))
            .merge(asm.post("/api/drafts/discard", api_discard_draft))
            .merge(asm.post("/api/drafts/promote", api_promote_draft))
            .merge(asm.post("/api/drafts/terminal-paths", api_draft_terminal_paths))
            .merge(asm.post(
                "/api/session-conflicts/resolve",
                api_resolve_session_conflict,
            ))
            // The Team Work dialog's New/Load flow: a team's config under a
            // workspace-relative directory, read and written inside the
            // workspace; see routes/team_config.rs module docs.
            .merge(asm.post("/api/team-config/read", api_team_config_read))
            .merge(asm.post("/api/team-config/write", api_team_config_write))
            // cs terminal survey reply: completes the parked survey
            // oneshot on the survey bus.
            .merge(asm.post("/api/survey/reply", api_survey_reply))
            // cs pane / cs paste reply: completes the parked window-bus oneshot
            // with the SPA's layout snapshot or clipboard payload. The clipboard
            // reply carries a base64 image, so the body limit clears a
            // `MAX_CLIPBOARD_BYTES` payload past axum's 2 MiB default.
            .merge(asm.post("/api/window/reply", api_window_reply).route_layer(
                DefaultBodyLimit::max(chan_shell::MAX_CONTROL_REQUEST_BYTES as usize),
            ))
            // Command-launcher Open: `cs open` semantics over HTTP (Contract C).
            // Workspace tenants only (a standalone terminal has no workspace to
            // open into); tunnel-reachable by design, see routes/open.rs.
            .merge(asm.post("/api/open", api_open))
            // cs session handover reply: the leader accepts/rejects a parked
            // `cs session handover`, unblocking the requester's CLI.
            .merge(asm.post("/api/session/handover/reply", api_session_handover_reply))
            .merge(asm.get("/api/fs/{*path}", api_read_file))
            .merge(asm.delete("/api/fs/{*path}", api_delete_file))
            // The progressive raw-text sink owns the semantic limit:
            // max(existing size, TEXT_WRITE_LIMIT). Any fixed framework
            // cap would reject a valid legacy-file shrink before it reaches
            // that policy and its atomic cleanup path.
            .merge(
                asm.put("/api/fs/{*path}", api_write_file)
                    .route_layer(DefaultBodyLimit::disable()),
            )
            .merge(asm.post("/api/move", api_move))
            .merge(asm.post("/api/fs/transfer", api_fs_transfer))
            .merge(asm.get("/api/search/files", api_search_files))
            .merge(asm.get("/api/search/content", api_search_content))
            .merge(asm.post("/api/search/workspace", api_search_workspace))
            .merge(asm.get("/api/index/status", api_index_status))
            .merge(asm.get("/api/indexing/state", api_indexing_state))
            // Per-workspace directory blocklist (additions on top of the global
            // baseline). PUT re-walks off the executor via the indexer.
            .merge(asm.get("/api/index/excluded-dirs", api_excluded_dirs_get))
            .merge(asm.put("/api/index/excluded-dirs", api_excluded_dirs_put))
            // First-boot workspace readiness for the locked OverlayShell:
            // poll the snapshot, submit a step decision.
            .merge(asm.get("/api/preflight", api_preflight))
            .merge(asm.post("/api/preflight/decision", api_preflight_decision))
            .merge(asm.get("/api/link-targets", api_link_targets))
            .merge(asm.get("/api/resolve-link", api_resolve_link))
            .merge(asm.get("/api/headings/{*path}", api_headings))
            .merge(asm.get("/api/links", api_links))
            // The whole workspace's graph is megabytes of JSON that repeats its
            // keys and paths, and a window fetches it again after every change.
            // A client that accepts gzip is sent a small fraction of it.
            .merge(
                asm.get("/api/graph", api_graph)
                    .route_layer(CompressionLayer::new().gzip(true)),
            )
            .merge(asm.get("/api/graph/languages", api_language_graph))
            .merge(asm.get("/api/fs-graph", api_fs_graph))
            .merge(asm.get("/api/inspector", api_inspector))
            // Prefix-matched mention completion. Editor
            // queries this to surface `@@<Name>` references across the
            // broader markdown corpus (not just contacts).
            .merge(asm.get("/api/mentions", api_get_mentions))
            .merge(asm.get("/api/backlinks/{*path}", api_backlinks))
            .merge(asm.get("/api/report/file", api_report_file))
            .merge(asm.get("/api/report/prefix", api_report_prefix))
            .merge(asm.get("/api/report/dir", api_report_dir))
            .merge(asm.get("/api/config", api_get_config))
            .merge(asm.get("/api/build-info", api_build_info))
            .merge(asm.get("/api/metrics", crate::routes::metrics::api_metrics))
            .merge(asm.get("/api/extensions", api_extensions))
            // Session blob keyed by window id (?w=<id>). The frontend
            // sends the window id as a query string (path-segment encode
            // would force special-character escaping for free-form ids);
            // the server matches that contract. GET on a missing key
            // returns 204, not 404, since "no session yet" is the normal
            // first-launch state.
            .merge(asm.get("/api/session", api_get_session))
            .merge(asm.put("/api/session", api_put_session))
            .merge(asm.delete("/api/session", api_delete_session))
            .merge(asm.get("/api/sessions", api_list_sessions))
            .merge(asm.post("/api/session/resume", crate::routes::api_resume_client))
            // Window enumeration (connected / saved), each row stamped with the
            // desktop's OS title. No desktop or web frontend fetches it: the
            // desktop's Window menu and `cs window list` read the library's
            // window records.
            .merge(asm.get("/api/windows", api_list_windows))
            // Image attachments cap. Axum's default body limit is
            // 2 MiB, which rejects routine phone photos and
            // screenshots; 50 MiB matches the editor's client-side
            // pre-flight in `imageBubble.ts` so an upload that
            // passes the browser check also passes here.
            .merge(
                asm.post("/api/attachments", api_post_attachment)
                    .route_layer(DefaultBodyLimit::max(50 * 1024 * 1024)),
            )
            .merge(asm.get("/api/contacts", api_get_contacts))
            // Google Contacts CSV exports run a few hundred KB for normal
            // address books and into the low MB for power users. axum's
            // 2 MB default would silently 413 the larger ones; cap at
            // 32 MiB so we cover the realistic ceiling without inviting
            // accidental DoS via huge uploads.
            .merge(
                asm.post("/api/contacts/import", api_post_contacts_import)
                    .route_layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
            )
            .merge(asm.get("/api/health", api_health))
            .merge(asm.get("/api/terminal/ws", api_terminal_ws))
            .merge(asm.get("/api/vnc/ws", api_vnc_ws))
            // Live co-editing doc sessions: one duplex socket per (editor
            // mount, document). Wire contract pinned in
            // path_gate/session/doc.rs.
            .merge(asm.get("/api/doc/ws", api_doc_ws))
            // One exchange of that socket over HTTP, for a page that cannot
            // hold one.
            .merge(
                asm.post("/api/doc/sync", api_doc_sync)
                    .route_layer(DefaultBodyLimit::max(DOC_SYNC_BODY_LIMIT)),
            )
            // Live Excalidraw scene sessions: one duplex socket per (canvas
            // mount, scene). Wire contract pinned in
            // path_gate/session/scene.rs.
            .merge(asm.get("/api/scene/ws", api_scene_ws))
            // Per-workspace Terminal-N sequence + cross-window roster seed.
            // Same handlers as the slim terminal router; the per-tenant registry
            // gives each workspace its own name sequence and roster.
            .merge(asm.get("/api/terminal/next-name", api_terminal_next_name))
            .merge(asm.get("/api/terminal/shells", api_terminal_shells))
            .merge(asm.get("/api/terminals/roster", api_terminals_roster))
            .merge(asm.post("/api/terminals", api_create_terminal))
            .merge(asm.delete("/api/terminals/{session}", api_delete_terminal))
            .merge(asm.post("/api/terminals/{session}/restart", api_restart_terminal))
            .merge(asm.post(
                "/api/terminals/{session}/broadcast",
                api_set_terminal_broadcast,
            ))
            .merge(asm.post(
                "/api/terminals/{session}/tmux-request",
                api_terminal_tmux_request,
            ))
            .merge(asm.get("/ws", ws_upgrade));
    // Read-only semantic-search state. Gated on
    // `embeddings` because the SemanticState payload + the
    // `chan-workspace` resolver behind it only exist when the candle
    // stack compiles in. Write routes (`enable` / `disable` /
    // `download`) sit in `settings_writes` and merge below.
    #[cfg(feature = "embeddings")]
    let api = api
        .merge(asm.get("/api/index/semantic/state", api_semantic_state))
        .merge(asm.get("/api/index/semantic/models", api_semantic_models));
    // Reports state is read-only + not settings-
    // gated (read-only views can land in any lane).
    let api = api.merge(asm.get("/api/index/reports/state", api_reports_state));
    // Screensaver state + verify are read-side.
    // /verify is unrestricted so non-owners can still unlock the
    // overlay on shared-machine scenarios.
    let api = api
        .merge(asm.get("/api/screensaver/state", api_screensaver_state))
        .merge(asm.post("/api/screensaver/verify", api_screensaver_verify));
    let api = api.merge(settings_writes);
    // Extension capability proxy. Over the gateway only the owner and a
    // grantee reach it, as they reach every tenant route: the gateway binds
    // an extension frame's link to the signed-in user who opened it and
    // forwards the frame's requests as that user.
    let extension_proxy = Router::new()
        .merge(asm.any_external("/_chan/extensions/{id}/{capability}/", proxy_extension_root))
        .merge(asm.any_external(
            "/_chan/extensions/{id}/{capability}/{*path}",
            proxy_extension,
        ))
        // Outermost on the namespace: every response leaving these
        // routes carries the extension response policy so the
        // opaque-origin frame reads true statuses instead of a CORS mask.
        .route_layer(middleware::from_fn(extension_response_policy));
    let api = api.merge(extension_proxy);
    let app = Router::new()
        .merge(api)
        .merge(asm.fallback_static(serve_static))
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .layer(axum::Extension(extension_tenant))
        .layer(axum::Extension(extension_catalog))
        .layer(TraceLayer::new_for_http().make_span_with(redacted_request_span))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(Arc::clone(state));
    #[cfg(test)]
    let app = crate::refusal_check::check(app);
    // Each request is a top-level operation of the path gate's checks.
    #[cfg(test)]
    let app = app.layer(middleware::from_fn(
        |request: axum::extract::Request, next: middleware::Next| {
            crate::path_gate::top_level(next.run(request))
        },
    ));
    app
}

/// The routes of a workspace-less terminal tenant.
///
/// Mounts ONLY the routes a terminal-only SPA needs: the terminal PTY
/// surface (ws + CRUD + restart), the per-window session blob, the
/// event/pane `/ws` bus, build-info / health, and the SPA shell
/// fallback. No file / graph / index / drafts / contacts / inspector /
/// settings route is present (they all require a live workspace), so a stray
/// workspace-content request 404s. Auth + serve_static are layered identically to
/// [`workspace_routes`] so `/api/*` stays tokened -- a PTY is shell
/// access.
fn terminal_routes(asm: &mut Assembly, state: &Arc<AppState>) -> Router {
    let api =
        Router::new()
            .merge(asm.get("/api/terminal/ws", api_terminal_ws))
            .merge(asm.get("/api/vnc/ws", api_vnc_ws))
            // Per-tenant Terminal-N name sequence: standalone terminal windows
            // share this one tenant -> one global sequence. The full router
            // mounts the same route for per-workspace sequences.
            .merge(asm.get("/api/terminal/next-name", api_terminal_next_name))
            // Selectable shells. Mounted here as well as on the full router: a
            // terminal-only window is served by THIS one and is the likeliest
            // place to want a profile picker.
            .merge(asm.get("/api/terminal/shells", api_terminal_shells))
            // Cross-window roster seed; live updates ride the `/ws` bus.
            .merge(asm.get("/api/terminals/roster", api_terminals_roster))
            .merge(asm.post("/api/terminals", api_create_terminal))
            .merge(asm.delete("/api/terminals/{session}", api_delete_terminal))
            .merge(asm.post("/api/terminals/{session}/restart", api_restart_terminal))
            // Cross-window broadcast toggle (Group broadcast / per-row, other windows).
            .merge(asm.post(
                "/api/terminals/{session}/broadcast",
                api_set_terminal_broadcast,
            ))
            .merge(asm.post(
                "/api/terminals/{session}/tmux-request",
                api_terminal_tmux_request,
            ))
            // Standalone-terminal file transfer: `cs upload` / `cs download` from a
            // workspace-less terminal land here (cwd / shell-uid scoped). The
            // handlers re-root the path at `/` and pre-flight read/write access.
            .merge(
                asm.post(
                    "/api/fs/upload",
                    crate::routes::transfer::api_terminal_upload_file,
                )
                .route_layer(DefaultBodyLimit::disable()),
            )
            .merge(asm.post(
                "/api/transfers/cancel",
                crate::routes::transfer::api_cancel_transfer,
            ))
            .merge(asm.get(
                "/api/fs/{*path}",
                crate::routes::transfer::api_terminal_read_file,
            ))
            // Standalone Files application over `state.standalone_files`. Every
            // handler snapshots that bundle and answers 404 on a tenant that did
            // not construct it, so the unconditional mounts are safe on control
            // terminals too. The bare-GET read and the `?app=files` upload are
            // NOT mounted here: those paths belong to the transfer handlers
            // above (axum refuses a duplicate method+path at build time), which
            // dispatch into the Files lanes internally.
            .merge(asm.get(
                "/api/fs/context",
                crate::routes::standalone_fs::api_standalone_fs_context,
            ))
            .merge(asm.get(
                "/api/fs",
                crate::routes::standalone_fs::api_standalone_list_files,
            ))
            .merge(
                asm.post(
                    "/api/fs",
                    crate::routes::standalone_fs::api_standalone_create_file,
                )
                .route_layer(DefaultBodyLimit::max(FS_CREATE_BODY_LIMIT)),
            )
            // The progressive raw-text sink owns the semantic limit
            // (max(existing size, TEXT_WRITE_LIMIT)); a fixed framework cap
            // would reject a valid legacy-file shrink before it reaches that
            // policy, same as the workspace mount.
            .merge(
                asm.put(
                    "/api/fs/{*path}",
                    crate::routes::standalone_fs::api_standalone_write_file,
                )
                .route_layer(DefaultBodyLimit::disable()),
            )
            .merge(asm.delete(
                "/api/fs/{*path}",
                crate::routes::standalone_fs::api_standalone_delete_file,
            ))
            .merge(asm.post(
                "/api/move",
                crate::routes::standalone_fs::api_standalone_move,
            ))
            .merge(asm.post(
                "/api/fs/transfer",
                crate::routes::standalone_fs::api_standalone_fs_transfer,
            ))
            // Same attachment cap as the workspace mount so an upload passing
            // the editor's client-side preflight also passes here.
            .merge(
                asm.post(
                    "/api/attachments",
                    crate::routes::standalone_fs::api_standalone_post_attachment,
                )
                .route_layer(DefaultBodyLimit::max(50 * 1024 * 1024)),
            )
            // Per-library drafts over `state.standalone_files.drafts`. Same
            // wire shapes as the workspace draft routes; paths are mini wire
            // paths, so draft content rides the `/api/fs` lanes above. Each
            // handler answers 404 on a tenant that serves no drafts, so the
            // unconditional mounts are safe on control terminals too.
            .merge(asm.post(
                "/api/drafts/new",
                crate::routes::standalone_drafts::api_standalone_create_draft,
            ))
            .merge(asm.post(
                "/api/diagrams/new",
                crate::routes::standalone_drafts::api_standalone_create_diagram,
            ))
            .merge(asm.post(
                "/api/drafts/inspect",
                crate::routes::standalone_drafts::api_standalone_inspect_draft,
            ))
            .merge(asm.post(
                "/api/drafts/discard",
                crate::routes::standalone_drafts::api_standalone_discard_draft,
            ))
            .merge(asm.post(
                "/api/drafts/promote",
                crate::routes::standalone_drafts::api_standalone_promote_draft,
            ))
            .merge(asm.get("/api/build-info", api_build_info))
            .merge(asm.get("/api/metrics", crate::routes::metrics::api_metrics))
            .merge(asm.get("/api/health", api_health))
            // Global preferences: Settings opens the shared configuration surface,
            // which reads and writes the `terminal` sub-config here. Both handlers
            // are workspace-free (editor_prefs + server_config + the registry
            // view), so they are safe on the slim tenant. PATCH skips the tunnel
            // settings_guard: a terminal window is always a local desktop mount,
            // never a tunnel run.
            .merge(asm.get("/api/config", api_get_config))
            .merge(asm.patch("/api/config", api_patch_config))
            // Per-window layout blob: the terminal SPA persists its split /
            // tab layout here keyed by `?w=<window-label>`, same contract as
            // workspace mode.
            .merge(asm.get("/api/session", api_get_session))
            .merge(asm.put("/api/session", api_put_session))
            .merge(asm.delete("/api/session", api_delete_session))
            .merge(asm.get("/api/sessions", api_list_sessions))
            .merge(asm.post("/api/session/resume", crate::routes::api_resume_client))
            // Window enumeration (connected / saved), each row stamped with
            // the desktop's OS title. No desktop or web frontend fetches it:
            // the desktop's Window menu and `cs window list` read the
            // library's window records.
            .merge(asm.get("/api/windows", api_list_windows))
            // Blocked-CLI reply routes: the SPA completes `cs pane`
            // (window bus) and `cs terminal survey` (survey bus) round
            // trips here. Both buses are workspace-free, and the terminal
            // tenant's control socket parks on the same Arcs. `cs paste`
            // rides the same window bus and its reply carries a base64 image,
            // so the body limit is raised past axum's 2 MiB default to clear
            // a `MAX_CLIPBOARD_BYTES` payload (else a normal photo 413s).
            .merge(asm.post("/api/window/reply", api_window_reply).route_layer(
                DefaultBodyLimit::max(chan_shell::MAX_CONTROL_REQUEST_BYTES as usize),
            ))
            .merge(asm.post("/api/survey/reply", api_survey_reply))
            // cs session handover reply: the leader accepts/rejects a parked
            // `cs session handover`, unblocking the requester's CLI.
            .merge(asm.post("/api/session/handover/reply", api_session_handover_reply))
            // Events / broadcast / pane bus.
            .merge(asm.get("/ws", ws_upgrade));
    let app = Router::new()
        .merge(api)
        .merge(asm.fallback_static(serve_static))
        .method_not_allowed_fallback(crate::error::method_not_allowed)
        .layer(TraceLayer::new_for_http().make_span_with(redacted_request_span))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(Arc::clone(state));
    #[cfg(test)]
    let app = crate::refusal_check::check(app);
    app
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use axum::body::Body;
    use axum::http::{header, StatusCode};
    use axum::response::Response;
    use tower::ServiceExt;

    use super::super::http::MintWitness;
    use super::*;
    use crate::route_authority::test_support::probe;
    use crate::route_authority::{ArmEffect, ExternalKind, RouteEffect, RouteTable, Verb};
    use crate::state::test_support::{make_test_state, make_test_state_with_token};

    fn keys(table: RouteTable) -> BTreeSet<(Verb, &'static str)> {
        table
            .iter()
            .map(|(verb, path, ..)| (*verb, *path))
            .collect()
    }

    /// What each tenant's builder registers is its table's key set, no key
    /// more and none less, and no row is left unproduced.
    #[test]
    fn each_tenants_builder_produces_exactly_its_tables_keys() {
        let state = make_test_state(false);
        let mut workspace = Assembly::new(&state.workspace, TenantTable::Workspace);
        let _ = workspace_routes(&mut workspace, &state, extensions::empty_catalog());
        assert_eq!(workspace.produced(), keys(TenantTable::Workspace.rows()));
        assert_eq!(workspace.finish(), []);

        let mut terminal = Assembly::new(&state.workspace, TenantTable::Terminal);
        let _ = terminal_routes(&mut terminal, &state);
        assert_eq!(terminal.produced(), keys(TenantTable::Terminal.rows()));
        assert_eq!(terminal.finish(), []);
    }

    async fn send(router: &Router, verb: Verb, path: &str, bearer: Option<&str>) -> Response {
        let mut request = probe(verb, path).header(header::CONTENT_TYPE, "application/json");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            router
                .clone()
                .oneshot(request.body(Body::from("{")).expect("request")),
        )
        .await
        .unwrap_or_else(|_| panic!("{verb:?} {path} did not answer"))
        .expect("infallible router")
    }

    /// Whether a row of `effect` holds a ticket, said here apart from the
    /// code under test: a gated row, or a mixed row with a gated or pinned
    /// arm.
    fn holds_ticket(effect: RouteEffect) -> bool {
        match effect {
            RouteEffect::Gated(_) => true,
            RouteEffect::Mixed(arms) => arms
                .iter()
                .any(|arm| matches!(arm.1, ArmEffect::Gated(_) | ArmEffect::Pinned(_))),
            _ => false,
        }
    }

    /// Every row a tenant registers by its method passes through the mint
    /// bound to that row, which issues it a slot of its own nonce and a
    /// ticket exactly where its effect has a gated or pinned arm. The rows
    /// registered without a mint, the extension proxy's and the fallback,
    /// pass through none.
    #[tokio::test]
    async fn every_registered_method_is_issued_what_its_effect_says() {
        let state = make_test_state(false);
        let workspace_tickets = if cfg!(feature = "embeddings") { 35 } else { 31 };
        for (name, router, table, tickets) in [
            (
                "workspace",
                test_workspace_router(&state, extensions::empty_catalog()),
                TenantTable::Workspace,
                workspace_tickets,
            ),
            (
                "terminal",
                test_terminal_router(&state),
                TenantTable::Terminal,
                0,
            ),
        ] {
            let mut nonces = BTreeSet::new();
            let mut ticketed = 0;
            for &(verb, path, _, effect) in table.rows() {
                let unminted =
                    verb == Verb::Any || effect == RouteEffect::External(ExternalKind::Extension);
                let uri = if verb == Verb::Any {
                    "/no/such/asset"
                } else {
                    path
                };
                let sent = if verb == Verb::Any { Verb::Get } else { verb };
                let response = send(&router, sent, uri, None).await;
                let witness = response.extensions().get::<MintWitness>();
                if unminted {
                    assert_eq!(witness, None, "{name}: {verb:?} {path} holds no mint");
                    continue;
                }
                let Some(witness) = witness else {
                    panic!("{name}: {verb:?} {path} passed no mint");
                };
                assert_eq!((witness.verb, witness.path), (verb, path), "{name}");
                let Some(issued) = witness.issued else {
                    panic!("{name}: {verb:?} {path} was issued no slot");
                };
                assert_eq!(
                    issued.ticket,
                    holds_ticket(effect),
                    "{name}: {verb:?} {path} with {effect:?}"
                );
                assert!(
                    nonces.insert(issued.nonce.0),
                    "{name}: {verb:?} {path} shares a nonce"
                );
                ticketed += usize::from(issued.ticket);
            }
            assert!(!nonces.is_empty(), "{name}: no minted row was sent");
            assert_eq!(ticketed, tickets, "{name}: rows that hold a ticket");
        }
    }

    async fn head(router: &Router, uri: &str) -> Response {
        router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(uri)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    /// A HEAD of a socket row is refused by the mint with the upgrade's own
    /// 405, whatever its query, and is issued no slot; a HEAD of a file read
    /// is served by the GET handler through its mint, with the row's ticket.
    #[tokio::test]
    async fn the_mint_refuses_a_head_of_a_socket_row() {
        let router = test_workspace_router(&make_test_state(false), extensions::empty_catalog());
        for (uri, path) in [
            ("/api/doc/ws?path=a.md&w=w1", "/api/doc/ws"),
            ("/api/doc/ws", "/api/doc/ws"),
            ("/api/scene/ws?path=a.excalidraw&w=w1", "/api/scene/ws"),
            ("/api/scene/ws", "/api/scene/ws"),
        ] {
            let response = head(&router, uri).await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/plain; charset=utf-8",
                "{uri}"
            );
            assert_eq!(response.headers()[header::CONTENT_LENGTH], "28", "{uri}");
            assert_eq!(
                response.extensions().get::<MintWitness>(),
                Some(&MintWitness {
                    verb: Verb::Get,
                    path,
                    issued: None
                }),
                "{uri}: the mint answered and issued no slot"
            );
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .expect("body");
            assert!(body.is_empty(), "{uri}: a HEAD answer has no body");
        }
        let response = head(&router, "/api/fs/a.md").await;
        let witness = response
            .extensions()
            .get::<MintWitness>()
            .expect("a HEAD of a file read passes the GET row's mint");
        assert_eq!((witness.verb, witness.path), (Verb::Get, "/api/fs/{*path}"));
        assert!(
            witness.issued.is_some_and(|issued| issued.ticket),
            "the HEAD is issued the GET row's ticket"
        );
        // The handler answered: its cell is empty.
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn the_rejection_set_admits_nothing_under_a_prefix() {
        use crate::desktop_window_ops::DesktopBridge;
        use crate::path_gate::http::test_support::issued;
        use chan_library::UnserveMode;

        // Tenant construction loads process-wide settings and shell caches.
        const CHILD: &str = "CHAN_TEST_PREFIX_REJECTIONS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let caller = std::thread::current()
                .name()
                .expect("libtest caller")
                .to_owned();
            let home = tempfile::tempdir().unwrap();
            let output = tokio::time::timeout(
                std::time::Duration::from_secs(90),
                tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        &caller,
                        "--nocapture",
                        "--test-threads=2",
                        "--color=never",
                    ])
                    .env(CHILD, "1")
                    .env("CHAN_HOME", home.path())
                    .env("HOME", home.path())
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .expect("tenant builders finish")
            .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let passed = format!("test {caller} ... ok");
            assert!(
                output.status.success() && stdout.lines().any(|line| line == passed),
                "tenant builder child failed or missed its test: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let home = std::path::PathBuf::from(std::env::var_os("CHAN_HOME").unwrap());
        let root = tempfile::tempdir().unwrap();
        let library = chan_workspace::Library::open_at(home.join("library.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        workspace.write_text("note.md", "unchanged\n").unwrap();
        let config = crate::ServeConfig {
            addr: ([127, 0, 0, 1], 0).into(),
            prefix: "/w".into(),
            no_token: false,
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: true,
            verbose: false,
        };
        let mut built = build_app(
            library.clone(),
            Arc::clone(&workspace),
            &config,
            DesktopBridge::default(),
            UnserveMode::Standalone,
            None,
        )
        .await
        .unwrap();
        let mut terminal = build_terminal_app(
            library,
            chan_library::TerminalTenantOptions::default(),
            &config,
            DesktopBridge::default(),
            UnserveMode::Standalone,
            None,
            crate::bulk_transfer::BulkTransferLane::new(),
        )
        .await
        .unwrap();
        for (router, verb, uri) in [
            (&built.app, Verb::Post, "/w/api/index/rebuild"),
            (&terminal.app, Verb::Put, "/w/api/session"),
        ] {
            let response = send(router, verb, uri, None).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(response.extensions().get::<MintWitness>(), None, "{uri}");
        }
        let bearer = built.token.as_deref().expect("workspace bearer");
        for uri in [
            "/w/api/storage/reset",
            "/w/api/metadata/import",
            "/w/api/index/rebuild",
        ] {
            let response = send(&built.app, Verb::Post, uri, Some(bearer)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(response.extensions().get::<MintWitness>(), None, "{uri}");
        }
        let mut over = br#"{"path":"over.md","is_dir":false,"content":"x"}"#.to_vec();
        over.resize(FS_CREATE_BODY_LIMIT + 1, b' ');
        let log = built.state.workspace.gate.test_witness();
        for (verb, uri, row, body, status) in [
            (
                Verb::Put,
                "/w/api/fs/note.md?expected_mtime=abc",
                "/api/fs/{*path}",
                Body::from("changed"),
                StatusCode::BAD_REQUEST,
            ),
            (
                Verb::Post,
                "/w/api/fs",
                "/api/fs",
                Body::from(over),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                Verb::Post,
                "/w/api/fs/upload",
                "/api/fs/upload",
                Body::from("{}"),
                StatusCode::BAD_REQUEST,
            ),
            (
                Verb::Get,
                "/w/api/doc/ws?path=note.md&w=win-1",
                "/api/doc/ws",
                Body::empty(),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = built
                .app
                .clone()
                .oneshot(
                    probe(verb, uri)
                        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .expect("request"),
                )
                .await
                .expect("infallible router");
            assert_eq!(response.status(), status, "{uri}");
            let mint = response
                .extensions()
                .get::<MintWitness>()
                .expect("row minted");
            assert_eq!((mint.verb, mint.path), (verb, row), "{uri}");
            let slot = issued(&response);
            assert!(slot.ticket, "{uri}");
            assert_eq!(log.branches_of(slot.nonce), [], "{uri}");
        }
        for path in ["/api/doc/ws", "/api/scene/ws"] {
            let uri = format!("/w{path}");
            let response = send(&built.app, Verb::Head, &uri, Some(bearer)).await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
            assert_eq!(
                response.extensions().get::<MintWitness>(),
                Some(&MintWitness {
                    verb: Verb::Get,
                    path,
                    issued: None
                }),
                "{uri}"
            );
        }
        // Only the workspace has a move store to replay before serving.
        let replay = crate::path_gate::witness::AdmissionRecord {
            op: crate::path_gate::Op::Recover,
            keys: vec![],
            generation: 0,
        };
        for (app, expected) in [(&built, vec![replay]), (&terminal, vec![])] {
            let log = app.state.workspace.gate.test_witness();
            assert_eq!(log.branches(), []);
            assert_eq!(log.admissions(), expected);
            assert_eq!(log.effects(), []);
        }
        assert_eq!(workspace.read_text("note.md").unwrap(), "unchanged\n");
        assert!(!root.path().join("over.md").exists());
        built.tasks.shutdown().await;
        terminal.tasks.shutdown().await;
    }

    /// A request the bearer check or the settings guard refuses never
    /// reaches a mint: both sit outside it.
    #[tokio::test]
    async fn a_request_refused_by_auth_or_the_settings_guard_reaches_no_mint() {
        const REBUILD: &str = "/api/index/rebuild";
        let tokened = make_test_state_with_token("tenant-bearer");
        for (name, router, verb, path) in [
            (
                "workspace",
                test_workspace_router(&tokened, extensions::empty_catalog()),
                Verb::Post,
                REBUILD,
            ),
            (
                "terminal",
                test_terminal_router(&tokened),
                Verb::Put,
                "/api/session",
            ),
        ] {
            let refused = send(&router, verb, path, None).await;
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{name}");
            assert_eq!(refused.extensions().get::<MintWitness>(), None, "{name}");
            let admitted = send(&router, verb, path, Some("tenant-bearer")).await;
            assert!(
                admitted.extensions().get::<MintWitness>().is_some(),
                "{name}: the same request with its bearer reaches the mint"
            );
        }

        let locked = test_workspace_router(&make_test_state(true), extensions::empty_catalog());
        let open = test_workspace_router(&make_test_state(false), extensions::empty_catalog());
        for path in ["/api/storage/reset", "/api/metadata/import", REBUILD] {
            let refused = send(&locked, Verb::Post, path, None).await;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
            assert_eq!(refused.extensions().get::<MintWitness>(), None, "{path}");
            let admitted = send(&open, Verb::Post, path, None).await;
            assert!(
                admitted.extensions().get::<MintWitness>().is_some(),
                "{path}: the same request with settings unlocked reaches the mint"
            );
        }
    }
}

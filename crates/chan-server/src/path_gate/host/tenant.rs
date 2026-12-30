//! The tenant's assembly. [`build_tenant_app`] builds a workspace or a
//! terminal tenant: its state, its owned tasks, its local sockets and its
//! prefixed router. The route layer's `TenantBuilder` impls mount tenants
//! through it for a host, and [`serve`] builds the standalone `chan serve`
//! tenant and runs it.

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Router;
use chan_workspace::{Library, ProgressCallback, WatchEvent, Workspace};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use super::cell::CellHandle;
use super::settle_recovery_records;
use crate::auth::{load_or_create_token, load_or_create_token_at, random_token};
use crate::bus::{self, make_progress_broadcast, make_watch_bridge};
use crate::config::ServerConfig;
#[cfg(feature = "embed-model")]
use crate::embed_seed;
use crate::extensions::{self, ExtensionRuntime};
use crate::path_gate::control::ControlAdapter;
use crate::path_gate::TenantWorkspace;
use crate::routes::spawn_roster_broadcaster;
use crate::self_writes::SelfWrites;
use crate::signal::now_unix_secs;
use crate::state::{AppState, WorkspaceCell};
use crate::terminal_sessions::{
    self, Registry as TerminalRegistry, RegistryConfig as TerminalRegistryConfig,
    TerminalProfilePrefs, TerminalProfilesResolver,
};
use crate::{
    control_socket, handover_bus, load_editor_prefs, mcp_bridge, path_gate, prime_terminal_shell,
    session_presence, session_roster, start_control_socket, submit_config, survey, window_presence,
    window_transfers, DesktopBridge, Error, MiniScopeResolver, PhoneRouteBuilder, RouteLayer,
    ServeConfig, StderrIndexProgress, TeeProgress,
};

/// Bundle returned by [`build_tenant_app`]: the prefixed axum app plus the
/// pieces `serve()` needs out-of-band (token for the launch URL,
/// last_activity for the idle watcher). The watch handle and
/// indexer live inside the router's state, so dropping the router
/// drops them; callers do not need to keep a separate handle.
pub(crate) struct AppArtifacts {
    pub(crate) app: Router,
    pub(crate) token: Option<String>,
    pub(crate) last_activity: Arc<AtomicU64>,
    /// The tenant, for the serve loop's reindex cancel at the shutdown,
    /// which reads the live cell then: no stale indexer handle is kept
    /// alive across a storage reset's or a metadata import's swap.
    pub(crate) shutdown: TenantShutdown,
    /// Bounded owner for the terminal/session/document/scene background
    /// tasks. Hosted and standalone teardown both await it before the
    /// workspace cell and route state can drop.
    pub(crate) tasks: chan_library::TenantTaskOwner,
    /// The bulk transfer lane's lifecycle owner, held here so the lane
    /// outlives every route that can submit to it. `AppState` deliberately
    /// carries only a tenant handle, so this is the only thing keeping the
    /// workers alive; dropping the last one shuts the lane down and joins
    /// them.
    pub(crate) bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
    /// The URL prefix injected into the SPA shell as
    /// `<meta name="chan-prefix">`. Immutable, set from `ServeConfig::prefix`
    /// at construction: a devserver tenant serves at its public slug even
    /// when a tunnel connects. Shared with `AppState::prefix` and with
    /// `TenantArtifacts::prefix` when a host mounts the tenant.
    pub(crate) prefix: Arc<str>,
    /// MCP socket bridge handle. Held here (not on AppState) so the
    /// accept-loop closures don't have to keep the AppState alive
    /// past serve() unwind. Drop = abort accept loop + unlink socket.
    /// `None` when the bridge failed to bind (best-effort: agents
    /// fall back to v1 black-box mode).
    pub(crate) mcp_bridge: Option<mcp_bridge::BridgeHandle>,
    /// First-party control socket for local CLI helpers. Held for
    /// the same lifetime as the MCP bridge.
    pub(crate) control_socket: Option<control_socket::ControlHandle>,
    /// Live PTY registry handle. The router's state owns it too; this
    /// copy lets a host (chan-desktop's embedded server) answer
    /// "does window X still have shells?" without going through HTTP
    /// (`WorkspaceHost::live_terminal_count` counts them here).
    pub(crate) terminal_sessions: Arc<TerminalRegistry>,
    /// The router's state, the same `Arc` the router serves from.
    pub(crate) state: Arc<AppState>,
    /// Shutdown signal sender. Fed by SIGINT/SIGTERM and (optionally)
    /// the idle-timeout watcher. Receivers live on `AppState` and in
    /// `serve()` for the runloop select.
    pub(crate) shutdown_tx: Arc<watch::Sender<bool>>,
}

/// The standalone serve's handle on its tenant for the shutdown: the one
/// thing it can do is start the reindex cancel
/// ([`Self::cancel_reindex_at_shutdown`]).
pub(crate) struct TenantShutdown(TenantWorkspace);

impl TenantShutdown {
    /// Spawn the side task that cancels the reindex of the indexer the
    /// tenant's cell holds once `shutdown` fires
    /// ([`path_gate::session::cancel_reindex_at_shutdown`]).
    pub(crate) fn cancel_reindex_at_shutdown(
        &self,
        shutdown: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        path_gate::session::cancel_reindex_at_shutdown(&self.0, shutdown)
    }
}

/// Tenant-specific capabilities and their backing stores.
pub(super) enum TenantKind {
    Workspace {
        workspace: Arc<Workspace>,
        extension_catalog: Arc<extensions::ExtensionCatalog>,
    },
    /// The workspace-less tenant behind standalone terminal windows: the
    /// library's shared terminal tenant (the desktop mounts it at
    /// `/terminal`, the devserver at `/api/terminal`), whose windows load the
    /// SPA in `?kind=terminal` mode, and the desktop's control terminals. It
    /// omits the watcher, indexer and MCP bridge, since there is no workspace
    /// to watch, index or expose, and its PTYs start in the tenant root
    /// (`cwd`, else the user's home directory) rather than a workspace root.
    /// The slim router mounts no
    /// workspace-content route, so a workspace-only request (`/api/graph`,
    /// `/api/index/status`, ...) 404s instead of reaching the empty
    /// `workspace_cell`. It still binds a control socket so `cs` works inside
    /// its terminals: terminal, pane, survey and window commands run, and
    /// workspace commands refuse with the standalone-terminal message.
    /// `session_dir` is the durable layout store of a shared terminal, which
    /// is also what lets it serve Files where the platform supports the
    /// surface and its construction succeeds; `None` keeps layouts in memory
    /// and serves terminals only. `cwd` is where the PTYs start (a
    /// default-terminal launch's `--dir`); `None` is the home directory.
    /// `token_file` persists the tenant's bearer across restarts, as a
    /// workspace's token directory does; `None` mints one per build.
    Terminal {
        session_dir: Option<PathBuf>,
        drafts_store_root: Option<PathBuf>,
        cwd: Option<PathBuf>,
        token_file: Option<PathBuf>,
    },
}

/// Inputs shared by workspace and terminal tenant construction. Named fields
/// distinguish the host handles and optional control identity at call sites.
struct TenantBuild {
    client_sessions: Arc<chan_library::client_sessions::ClientSessions>,
    library: Library,
    tenant: TenantKind,
    desktop: crate::desktop_window_ops::DesktopBridge,
    unserve: chan_library::UnserveMode,
    control_identity: Option<String>,
    /// The process lane this tenant admits bulk transfers against. Passed in
    /// rather than created here so every tenant in a hosted process shares one
    /// allocation and one bound.
    bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
}

#[cfg(test)]
pub(crate) async fn build_app(
    library: Library,
    workspace: Arc<Workspace>,
    config: &ServeConfig,
    desktop: crate::desktop_window_ops::DesktopBridge,
    unserve: chan_library::UnserveMode,
    control_identity: Option<String>,
) -> Result<AppArtifacts, Error> {
    build_tenant_app(
        TenantBuild {
            library,
            tenant: TenantKind::Workspace {
                workspace,
                extension_catalog: extensions::empty_catalog(),
            },
            desktop,
            unserve,
            control_identity,
            bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
            client_sessions: chan_library::client_sessions::ClientSessions::new(),
        },
        config,
    )
    .await
}

/// A terminal tenant as the route layer builds one, for a test that takes
/// the tenant's artifacts as they come: the tenant gets client sessions of
/// its own, and its terminals run `options.program` as the route layer's
/// do ([`build_terminal_artifacts`]).
#[cfg(test)]
pub(crate) async fn build_terminal_app(
    library: Library,
    options: chan_library::TerminalTenantOptions,
    config: &ServeConfig,
    desktop: DesktopBridge,
    unserve: chan_library::UnserveMode,
    control_identity: Option<String>,
    bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
) -> Result<AppArtifacts, Error> {
    build_terminal_artifacts(options, config, |tenant| TenantBuild {
        library,
        tenant,
        desktop,
        unserve,
        control_identity,
        bulk_transfer,
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
    })
    .await
}

/// Build a terminal tenant from `options`, around the rest of its inputs,
/// which `build` makes for the tenant's kind: its PTYs start in
/// `options.cwd`, its layouts, drafts and bearer are kept where `options`
/// says, and its terminals run `options.program`, where set, in place of
/// the default shell. The route layer's build and the tests' take
/// `options` whole through here, so neither can leave the program out.
async fn build_terminal_artifacts(
    options: chan_library::TerminalTenantOptions,
    config: &ServeConfig,
    build: impl FnOnce(TenantKind) -> TenantBuild,
) -> Result<AppArtifacts, Error> {
    let chan_library::TerminalTenantOptions {
        program,
        cwd,
        session_dir,
        drafts_store_root,
        token_file,
    } = options;
    let tenant = TenantKind::Terminal {
        session_dir,
        drafts_store_root,
        cwd,
        token_file,
    };
    let artifacts = build_tenant_app(build(tenant), config).await?;
    // The tenant's terminals run `program` (when set) rather than the
    // default shell; applied before the SPA can open the first one.
    artifacts.terminal_sessions.set_default_program(program);
    Ok(artifacts)
}

/// [`into_tenant_artifacts`], for a test that mounts a tenant it built.
#[cfg(test)]
pub(crate) fn test_into_tenant_artifacts(a: AppArtifacts) -> chan_library::TenantArtifacts {
    into_tenant_artifacts(a)
}

/// [`standalone_files_supported`], for a test that holds a built terminal
/// to the platform gate.
#[cfg(test)]
pub(crate) fn test_standalone_files_supported() -> bool {
    standalone_files_supported()
}

/// Build the tenant's state, owned tasks, local sockets and prefixed router.
/// Workspace tenants own indexing and editor authorities; terminal tenants
/// serve the standalone terminal and optional Files surface. Shared by
/// `serve()` and the `RouteLayer` tenant builder, through which the devserver
/// and chan-desktop mount their tenants, so every path serves byte-identical
/// request handling.
async fn build_tenant_app(build: TenantBuild, config: &ServeConfig) -> Result<AppArtifacts, Error> {
    let TenantBuild {
        client_sessions,
        library,
        tenant,
        desktop,
        unserve,
        control_identity,
        bulk_transfer,
    } = build;
    let token = if config.no_token {
        None
    } else {
        Some(match &tenant {
            TenantKind::Workspace { workspace, .. } => load_or_create_token(workspace.paths())?,
            // The devserver mounts this tenant before it serves anything, so
            // a token file it cannot use must not fail the start: the tenant
            // then serves a token that ends with this process, as one without
            // a file does.
            TenantKind::Terminal {
                token_file: Some(path),
                ..
            } => load_or_create_token_at(path).unwrap_or_else(|error| {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "terminal tenant token file unusable; serving a token that ends with this process"
                );
                random_token()
            }),
            TenantKind::Terminal {
                token_file: None, ..
            } => random_token(),
        })
    };

    // Seed the per-machine model cache from the embedded bundle when this
    // build ships one (`--features embed-model`). Cheap on every launch:
    // skipped once the default model is laid out at the target. Default
    // builds compile it out and rely on the chan-workspace runtime resolver
    // and the model download flow instead. Workspace tenants only: the model
    // backs the search index, and a terminal spawns no indexer.
    #[cfg(feature = "embed-model")]
    if matches!(tenant, TenantKind::Workspace { .. }) {
        embed_seed::seed_models_from_bundle();
    }

    // The indexer consumes the server's resource profile at boot.
    let server_config = ServerConfig::load().unwrap_or_else(|e| {
        tracing::warn!("malformed server config, falling back to defaults: {e}");
        ServerConfig::default()
    });
    // Install any per-agent submit-chord overrides from `submit.toml` in the
    // chan home (`$CHAN_HOME`, default `~/.chan`) into chan-shell, so a client
    // changing its submit behavior is a config edit, not a rebuild. A missing
    // or malformed file installs nothing, so the overrides already installed
    // in this process stand (the built-in defaults until a build installs some);
    // `CHAN_SUBMIT_<AGENT>` still wins at chord-application time.
    // Workspace-independent, so both kinds install it.
    submit_config::install();
    // Editor preferences (theme, fonts, pane widths, line spacing, date
    // format) join `ServerConfig` in the unified view over `/api/workspace`
    // and `/api/config`, and the terminal router mounts `/api/config` too, so
    // both kinds load them with the same fall-back policy. Workspace
    // preferences load after indexer startup; terminals load them before
    // constructing their event channels and standalone file surface.
    let terminal_prefs = matches!(tenant, TenantKind::Terminal { .. }).then(load_editor_prefs);

    // Unified event stream: every /ws subscriber gets watcher and
    // progress events from the same channel. Producers serialize to
    // JSON strings (with a `type` field as the discriminator); the WS
    // pump just forwards strings as text frames. Buffer of 256 is
    // enough headroom for typical bursts (mass rename, reindex
    // progress); slow subscribers see Lagged and skip ahead rather
    // than blocking the sender.
    let (events_tx, _) = broadcast::channel::<String>(256);
    // Indexer feed: raw WatchEvent for the background indexer
    // task. Larger buffer than the JSON channel because the
    // indexer's debounce loop drains every 200ms; bursts during
    // git pull / mass rsync land here without lagging. A terminal tenant
    // wires no producer to it; the feed exists so `AppState` keeps one shape
    // for both kinds.
    let (index_events_tx, _) = broadcast::channel::<WatchEvent>(1024);
    // Shared dedupe queue: server writes note their path here, the
    // watcher bridge consults it before forwarding so save->reload
    // echoes don't fire spurious external-edit prompts in the
    // editor. Indexer is NOT subject to this gate; in-app saves
    // must reindex.
    let self_writes = Arc::new(SelfWrites::new());
    // The scoped pub/sub registry is created here so the watcher
    // bridge can route scoped `fs` frames into it; the same
    // Arc is stored on AppState for the /ws handler and survives a
    // storage reset (the rebuilt bridge re-references it).
    let scope_registry = Arc::new(bus::ScopeRegistry::new());
    let workspace_setup = if let TenantKind::Workspace { workspace, .. } = &tenant {
        let search_aggression = server_config.effective_search_aggression(config.search_aggression);
        // Detect a cold (empty) index before the potentially slow pre-URL work
        // (the watcher registration on a large tree). On a cold start, print one
        // heads-up line here so a foreground `chan serve` on a large tree shows a
        // sign of life instead of a silent gap before the URL. A warm restart
        // leaves the index non-empty and stays quiet. The same flag gates the
        // stderr progress tee below.
        let cold_index = workspace.num_indexed().map(|n| n == 0).unwrap_or(false);
        if cold_index {
            eprintln!(
                "chan: first run on this workspace; the search index builds in the \
                     background after the URL below, so the editor and terminal are \
                     usable right away even on a large tree."
            );
        }
        // The watch bridge fans filesystem events onto the /ws broadcast and the
        // indexer feed. Registering the watcher is the one repo-size-scaling step on
        // the boot path: `notify`'s recursive registration walks the whole tree, and
        // on Linux inotify has no native recursive watch, so it installs one watch
        // per directory. The report's content scan, the larger cost, stays off this
        // path (it runs lazily on the first report query). Registration runs just
        // below, after the cell exists.
        let bridge = make_watch_bridge(
            &events_tx,
            &index_events_tx,
            &self_writes,
            &scope_registry,
            workspace.root().to_path_buf(),
        );
        let workspace_root = workspace.root().to_path_buf();
        // Background indexer: subscribes to index_events_tx, runs the
        // initial build if the index is empty, debounces incremental
        // reindexes 1s per path. Lives for the server's lifetime.
        // Progress fan-out: every `Workspace::reindex_with` tick (per-file
        // index, graph rebuild, embed batch) lands on the same /ws
        // stream as watch + LLM frames, with `type: "progress"`. The
        // status bar in the web app subscribes to drive the live
        // indexer pill. On a cold start we also tee that progress to stderr
        // so the background build isn't silent in the terminal.
        let broadcast_sink = make_progress_broadcast(&events_tx);
        let progress_sink: Arc<dyn ProgressCallback> = if cold_index {
            Arc::new(TeeProgress(vec![
                broadcast_sink,
                Arc::new(StderrIndexProgress {
                    verbose: config.verbose,
                    started: Instant::now(),
                    last_emit: Mutex::new(None),
                }),
            ]))
        } else {
            broadcast_sink
        };
        let indexer = Arc::new(crate::path_gate::indexer::Indexer::spawn(
            workspace.clone(),
            index_events_tx.subscribe(),
            true,
            search_aggression,
            progress_sink,
            events_tx.clone(),
        ));
        Some((workspace.clone(), workspace_root, bridge, indexer))
    } else {
        None
    };
    let editor_prefs = terminal_prefs.unwrap_or_else(load_editor_prefs);
    // Files belongs only to a durable shared terminal tenant. Capability
    // advertisement follows successful construction, including on platforms
    // where the file surface cannot be served.
    let standalone_files = match &tenant {
        TenantKind::Terminal {
            session_dir: Some(_),
            drafts_store_root,
            ..
        } => construct_standalone_files(&library, &scope_registry, drafts_store_root.as_deref()),
        _ => None,
    };
    let last_activity = Arc::new(AtomicU64::new(now_unix_secs()));
    let prefix: Arc<str> = config.prefix.as_str().into();
    // Shutdown channel: sender lives in artifacts so the serve loop
    // can fire it from SIGINT and the idle watcher; receivers live on
    // AppState (for ws_pump et al) and in serve() itself for the
    // graceful-shutdown select.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);

    // The tenant's path gate, before its workspace cell and its MCP bridge:
    // closed until the records a previous process left are loaded below.
    let gate = path_gate::PathGate::new();
    // The workspace those records are loaded from, the one this start
    // opened: a read of the cell finds none while another owner holds the
    // cell for writing, and the load must not be skipped.
    let startup_workspace = workspace_setup
        .as_ref()
        .map(|(workspace, ..)| Arc::clone(workspace));
    let (workspace_root, workspace_cell, mcp_socket) =
        if let Some((workspace, workspace_root, bridge, indexer)) = workspace_setup {
            // The MCP socket bridge comes up below, before AppState is
            // built, so the resolved socket path (or `None` on failure) is
            // part of the immutable state every handler observes.
            let socket_path = mcp_bridge::pick_socket_path();
            // Clone the workspace handle for the watcher registration before the cell
            // takes ownership of the original below.
            let watch_workspace = workspace.clone();
            let state_for_bridge: Arc<crate::state::WorkspaceCellLock> =
                Arc::new(tokio::sync::RwLock::new(Some(WorkspaceCell {
                    workspace,
                    // Filled by the registration step immediately below.
                    watch_handle: None,
                    indexer,
                })));
            // Register the filesystem watcher on the blocking pool and await it, so the
            // cell carries a live handle before this function returns and no detached
            // task is left holding a strong workspace handle (and its writer flock)
            // across a later close. This step is the notify registration only: the
            // report's content scan is lazy (first report query), so the awaited work
            // is bounded by `notify`'s recursive directory registration. A registration
            // failure (most often the Linux inotify watch limit,
            // fs.inotify.max_user_watches) leaves the watcher absent and external edits
            // reconcile on demand, rather than failing the boot.
            let watch_cell = state_for_bridge.clone();
            // Boot-timing anchor: on Linux this recursive registration installs one
            // inotify watch per directory, so it is the step most sensitive to tree
            // size.
            let watch_t0 = Instant::now();
            match tokio::task::spawn_blocking(move || watch_workspace.watch(bridge)).await {
                Ok(Ok(handle)) => {
                    tracing::debug!(
                        t_watch_registered_ms = watch_t0.elapsed().as_millis() as u64,
                        "boot: filesystem watcher registered"
                    );
                    if let Some(cell) = watch_cell.write().await.as_mut() {
                        cell.watch_handle = Some(handle);
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!("filesystem watcher registration failed: {e}");
                    eprintln!(
                        "NOTE: live file-watching is unavailable ({e}); external edits \
                         reconcile on demand. On Linux, raise fs.inotify.max_user_watches \
                         to re-enable it."
                    );
                }
                Err(join_err) => {
                    tracing::warn!("filesystem watcher registration task panicked: {join_err}");
                }
            }
            (workspace_root, state_for_bridge, Some(socket_path))
        } else {
            // Standalone terminals start in the tenant root (the mount's cwd,
            // else the user's home directory) and expose no workspace or MCP
            // bridge. The empty cell makes `try_workspace` report `Missing` on
            // any path that reaches it; the control socket refuses workspace
            // commands before that, by tenant kind.
            (
                chan_library::terminal_tenant_root(match &tenant {
                    TenantKind::Terminal { cwd, .. } => cwd.as_deref(),
                    TenantKind::Workspace { .. } => None,
                }),
                Arc::new(tokio::sync::RwLock::new(None)),
                None,
            )
        };
    // A standalone workspace unserves by exiting the process (its shutdown
    // signal); a hosted tenant asks the host to unmount the workspace tenant
    // serving the named root. A terminal has no workspace to unserve, so a
    // standalone terminal refuses, while a hosted terminal still carries the
    // host handle so a close that lands on its socket can unmount the right
    // workspace tenant by root.
    // The tenant's stop, shared by its task owner, its editor sockets, its
    // flushers' close and a standalone serve's close, which marks it a close.
    let tenant_stop = Arc::new(chan_library::TenantStop::default());
    let unserve_scope = match unserve {
        chan_library::UnserveMode::Standalone if matches!(tenant, TenantKind::Workspace { .. }) => {
            chan_library::UnserveScope::Standalone {
                root: workspace_root.clone(),
                shutdown_tx: shutdown_tx.clone(),
                editors: Arc::new(chan_library::StandaloneEditors::with_stop(Arc::clone(
                    &tenant_stop,
                ))),
            }
        }
        chan_library::UnserveMode::Host(weak) => chan_library::UnserveScope::Host(weak),
        chan_library::UnserveMode::Standalone | chan_library::UnserveMode::Unsupported => {
            chan_library::UnserveScope::Unsupported
        }
    };
    // One gate, shared by both editor registries and the routes.
    let doc_sessions = Arc::new(crate::path_gate::doc_sessions::DocRegistry::with_gate(
        Arc::clone(&gate),
    ));
    let scene_sessions = Arc::new(crate::path_gate::scene_sessions::SceneRegistry::with_gate(
        Arc::clone(&gate),
    ));
    let reopen_owed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // One registry for the tenant and, in tests, the state's field: a mark
    // taken through either sees every hold taken through the other.
    let provisional_folders = Arc::new(path_gate::ProvisionalFolders::default());
    // The tenant's workspace, assembled once. The control socket's adapter
    // and AppState each hold a clone of this one, and so the one cell, gate,
    // pair of registries and scope; the MCP bridge starts after it, so it
    // can be handed one.
    let tenant_workspace = path_gate::TenantWorkspace::assemble(path_gate::TenantParts {
        cell: workspace_cell.clone(),
        root: workspace_root.clone(),
        // The host's live registry handle, shared by every tenant: a terminal
        // has no workspace of its own, but `/api/config` still joins the
        // library's workspace list and transfer cap into the global view.
        library: library.clone(),
        gate: Arc::clone(&gate),
        docs: Arc::clone(&doc_sessions),
        scenes: Arc::clone(&scene_sessions),
        provisional: Arc::clone(&provisional_folders),
        reopen_owed: Arc::clone(&reopen_owed),
        scope: unserve_scope.clone(),
    });
    let (mcp_socket_path, mcp_bridge, mcp_ready) = match mcp_socket {
        Some(socket_path) => {
            // The bridge's sessions wait for the tenant's server factory,
            // sent below once the recovery records are loaded and the gate
            // is open; the sender drops when this function returns, and a
            // session that connects later reads the factory it holds.
            let (mcp_ready, ready) = watch::channel(None);
            let bridge = mcp_bridge::start(socket_path.clone(), ready);
            let (mcp_socket_path, mcp_bridge) = match bridge {
                Ok(handle) => {
                    if handle.socket_path().to_str().is_none() {
                        tracing::warn!(
                            "mcp bridge bound at {:?}, which is not UTF-8 and cannot be exported; \
                         opted-in terminals get no CHAN_MCP_* descriptor; tools cannot discover \
                         this workspace's MCP endpoint through it",
                            handle.socket_path(),
                        );
                    }
                    (Some(handle.socket_path().to_path_buf()), Some(handle))
                }
                Err(e) => {
                    tracing::warn!("mcp bridge bind failed at {}: {e}", socket_path.display());
                    (None, None)
                }
            };
            #[cfg(test)]
            mcp_bridge::readiness::note_endpoint(&workspace_root, mcp_socket_path.as_deref());
            (mcp_socket_path, mcp_bridge, Some(mcp_ready))
        }
        None => (None, None, None),
    };
    // The terminal registry is built below (it needs the resolved control
    // socket path for $CHAN_CONTROL_SOCKET), so the control socket gets an
    // empty cell now and we fill it once the registry exists. Category-2
    // control requests (cs term write / list) read it.
    let terminal_registry_cell: control_socket::TerminalRegistryCell =
        Arc::new(std::sync::OnceLock::new());
    // Survey bus: shared between the control socket (the blocked
    // `cs terminal survey` side) and AppState (the SPA reply route's
    // `complete_survey` side). Created before the control socket so the
    // accept loop can park surveys, and cloned onto AppState below.
    let survey_bus = Arc::new(survey::SurveyBus::new());
    // Window bus: same shape as the survey bus, for the blocked `cs pane`
    // layout query. The control socket parks the query oneshot; the SPA's
    // `POST /api/window/reply` route completes it through AppState below.
    let window_bus = Arc::new(crate::window_bus::WindowBus::new());
    // Handover bus: same shape again, for the blocked `cs session handover`.
    // The requester parks a oneshot here; the leader's answer (the SPA's
    // `POST /api/session/handover/reply` or its own CLI) completes it.
    let handover_bus = Arc::new(handover_bus::HandoverBus::new());
    // Shared by the `/ws` route (presence updates) and the host's window-set
    // assembly (cloned onto AppState below).
    let window_presence = Arc::new(window_presence::WindowPresence::new());
    // Per-window in-flight transfer count; shared with the host's close guard
    // the same way as presence (cloned into TenantArtifacts off AppState below).
    let window_transfers = Arc::new(window_transfers::WindowTransfers::new());
    // The leader/followers session for this tenant; the `/ws` pump joins it per
    // socket and the reaper below ages out disconnected participants.
    let client_sessions = client_sessions.tenant(
        &config.prefix,
        match tenant {
            TenantKind::Workspace { .. } => "workspace",
            TenantKind::Terminal { .. } => "terminal",
        },
    );
    let session_registry = Arc::new(session_presence::SessionRegistry::new());
    let session_reaper = session_roster::spawn_session_reaper(
        session_registry.clone(),
        events_tx.clone(),
        shutdown_rx.clone(),
    );
    // The socket must start before the terminal registry can name it.
    // Only its workspace creates need the state built from that registry.
    let control_state = Arc::new(std::sync::OnceLock::new());
    let (control_socket_env, control_socket) = start_control_socket(
        control_identity.as_deref(),
        &config.prefix,
        control_socket::ControlSocketCtx {
            library_id: control_identity.clone(),
            events_tx: events_tx.clone(),
            app_state: Arc::clone(&control_state),
            terminal_registry: terminal_registry_cell.clone(),
            survey_bus: survey_bus.clone(),
            window_bus: window_bus.clone(),
            session_registry: session_registry.clone(),
            client_sessions: client_sessions.clone(),
            handover_bus: handover_bus.clone(),
            desktop: desktop.clone(),
            tenant: match &tenant {
                TenantKind::Workspace { .. } => control_socket::ControlTenant::Workspace,
                TenantKind::Terminal { .. } => control_socket::ControlTenant::TerminalOnly,
            },
            adapter: ControlAdapter::new(tenant_workspace.clone()),
            standalone_files: standalone_files.clone(),
            tunnel_max_live: server_config.tunnel.max_live(),
        },
    );
    prime_terminal_shell();
    let terminal_sessions = Arc::new(TerminalRegistry::new(TerminalRegistryConfig {
        workspace_root: workspace_root.clone(),
        mcp_socket_path: mcp_socket_path.clone(),
        control_socket: control_socket_env,
        terminal: server_config.terminal.clone(),
    }));
    if let Some(library_id) = control_identity {
        terminal_sessions.install_library_id(library_id);
    }
    // The roster says whether a page holds each session's window, read from
    // the presence the `/ws` route registers into, and is pushed again when a
    // window that holds a session connects or disconnects.
    terminal_sessions.install_window_presence(window_presence.clone());
    if matches!(tenant, TenantKind::Terminal { .. }) {
        // A terminal-only tenant is long-lived but has neither the workspace
        // settings route nor its config-change push path. Pull the user's
        // declared profiles at each PTY spawn instead. Without it this tenant
        // spawns from the boot-time snapshot while `GET /api/terminal/shells`
        // answers from the live config, so the picker offers a profile that
        // clicking it does not open. `ServerConfig::load` reads the same
        // `config::default_path()` that the workspace PATCH persists through
        // `ServerConfig::save`; that path has one authority,
        // `chan_workspace::paths::config_dir()`, including its CHAN_HOME override.
        // A malformed or unreadable store returns None, so the registry keeps its
        // last good value and creation stays available (possibly stale until the
        // store becomes readable again).
        terminal_sessions.install_terminal_profiles_resolver(TerminalProfilesResolver::new(|| {
            ServerConfig::load()
                .ok()
                .map(|config| TerminalProfilePrefs {
                    profiles: config.terminal.profiles,
                    default_profile: config.terminal.default_profile,
                })
        }));
    }
    // Hand the live registry to the control socket so cs term write / list
    // can resolve sessions. Set-once; ignore a second set (never happens).
    let _ = terminal_registry_cell.set(terminal_sessions.clone());
    let session_dir = match &tenant {
        TenantKind::Workspace { .. } => None,
        TenantKind::Terminal { session_dir, .. } => session_dir.clone(),
    };
    // A durable layout store (the launcher's devserver terminal session dir)
    // means this tenant's window layouts live in `terminal_blob`. Wire the blob
    // reaper so an EXPLICIT window discard (cs window rm / a watcher reconcile)
    // drops the window's saved layout too -- the host's reap can't reach this
    // chan-server store directly. Ephemeral / control tenants (`None`) leave it
    // unset; their layout is in-memory and dies with the process.
    if let Some(dir) = session_dir.clone() {
        terminal_sessions.install_blob_reaper(terminal_sessions::BlobReaper::new(
            move |window_id: &str| {
                // A discard is authoritative for the id whichever standalone
                // namespace stored it, so delete defensively from both the
                // ordinary Terminal store and its Files child.
                let _ = crate::terminal_blob::delete(&dir, window_id);
                let _ =
                    crate::terminal_blob::delete(&crate::terminal_blob::files_dir(&dir), window_id);
            },
        ));
    }
    let terminal_sessions_handle = terminal_sessions.clone();
    let terminal_pruner = terminal_sessions.clone().spawn_pruner(shutdown_rx.clone());
    // Drain the per-session `cs terminal write` queues (deliver each next
    // poke when its agent goes idle). Sibling of the pruner.
    let terminal_drainer = terminal_sessions.clone().spawn_drainer(shutdown_rx.clone());
    let terminal_program_sampler = terminal_sessions
        .clone()
        .spawn_program_sampler(shutdown_rx.clone());
    // Push cross-window roster snapshots onto `/ws` on every session change
    // and every presence change of a window that holds a session.
    let terminal_roster_broadcaster = spawn_roster_broadcaster(
        terminal_sessions.clone(),
        events_tx.clone(),
        shutdown_rx.clone(),
    );

    let state = Arc::new(AppState {
        workspace: tenant_workspace.clone(),
        // The state's own handle and root, which tests read.
        #[cfg(test)]
        library,
        #[cfg(test)]
        workspace_root,
        #[cfg(test)]
        unserve: unserve_scope,
        #[cfg(test)]
        workspace_cell: workspace_cell.clone(),
        token: token.clone(),
        prefix: prefix.clone(),
        settings_disabled: config.settings_disabled,
        events_tx,
        index_events_tx,
        bulk_transfer: bulk_transfer
            .tenant()
            .with_stall_timeout(server_config.transfer.stall_timeout()),
        transfers: Arc::default(),
        server_config: Mutex::new(server_config),
        editor_prefs: Mutex::new(editor_prefs),
        config_revision: AtomicU64::new(1),
        config_write_serial: Mutex::new(()),
        self_writes,
        last_activity: last_activity.clone(),
        terminal_sessions,
        doc_sessions,
        #[cfg(test)]
        scene_sessions,
        #[cfg(test)]
        provisional_folders,
        #[cfg(test)]
        gate,
        shutdown_rx,
        scope_registry,
        survey_bus,
        window_bus,
        handover_bus,
        ephemeral_sessions: Mutex::new(std::collections::HashMap::new()),
        ephemeral_files_sessions: Mutex::new(std::collections::HashMap::new()),
        terminal_session_dir: session_dir,
        window_presence,
        session_registry,
        client_sessions,
        pending_window_commands: Arc::new(Default::default()),
        window_transfers,
        window_titles: desktop.window_titles.clone(),
        instance_id: random_token(),
        standalone_files,
        tenant_stop: Arc::clone(&tenant_stop),
        editor_hold_in_flight: std::sync::atomic::AtomicBool::new(false),
        #[cfg(test)]
        reopen_owed,
        #[cfg(test)]
        test_fixture: Default::default(),
    });
    let mut task_handles = vec![
        terminal_pruner,
        terminal_drainer,
        terminal_program_sampler,
        terminal_roster_broadcaster,
        session_reaper,
    ];
    #[cfg(test)]
    mcp_bridge::readiness::recovery_start(&state.workspace_root, &state).await;
    // Every recovery record a previous process left becomes a session (or a
    // draft) before the tenant serves a request, so no path whose text the
    // file lacks reads as free.
    if let Some(workspace) = startup_workspace {
        // A top-level operation of the path gate's checks.
        path_gate::top_level(path_gate::session::load_recoveries(
            &state.workspace,
            &workspace,
        ))
        .await;
    }
    // Ordinary admissions wait for the records above: the gate opens before
    // the flushers and reconcilers start and before the first request.
    state.workspace.gate.enable();
    // A standalone serve's close holds this tenant's editors through the
    // cell, as a host's close holds them through the tenant's artifacts.
    // The handle goes in once the records above are loaded and the gate is
    // open, so no close holds the cell or the editors while the load runs.
    // A close before then holds nothing and stops the process: no request
    // or tool was served yet, so a session holds only its record's text,
    // which the shutdown's close keeps.
    if let chan_library::UnserveScope::Standalone { editors, .. } = &state.workspace.scope {
        editors.install(Arc::new(CellHandle {
            cell: state.workspace.cell.clone(),
            state: Arc::downgrade(&state),
        }));
    }
    // The MCP bridge's sessions serve from here on, each of them a server
    // built from the tenant's factory: no request of any tool was read
    // before the records above were loaded.
    if let Some(ready) = &mcp_ready {
        ready.send_replace(Some(path_gate::host::McpServerFactory::for_tenant(&state)));
    }
    if matches!(tenant, TenantKind::Workspace { .. }) {
        let _ = control_state.set(Arc::downgrade(&state));
        // The shutdown's first step, shared by both flushers: the records
        // of both kinds before either kind's files.
        let flusher_stop =
            path_gate::session::flusher_stop(&state.workspace, Arc::clone(&tenant_stop));
        // Doc-session background tasks: the flusher debounces dirty
        // sessions to atomic CAS disk writes and runs the detach-grace
        // reaper; the reconciler folds raw watcher events back into live
        // sessions as synthetic `$disk` updates. Workspace apps only: the
        // terminal-only app has no workspace, no doc route, nothing to
        // flush.
        let doc_flusher = path_gate::session::spawn_doc_flusher(
            &state.workspace,
            state.self_writes.clone(),
            state.shutdown_rx.clone(),
            flusher_stop.clone(),
        );
        let doc_reconciler = path_gate::session::spawn_doc_reconciler(
            &state.workspace,
            state.index_events_tx.subscribe(),
            state.shutdown_rx.clone(),
        );
        // Scene-session background tasks: the same flusher/reconciler shape
        // for the Excalidraw authority (element-level sessions instead of
        // update logs). Workspace apps only, like the doc tasks above.
        let scene_flusher = path_gate::session::spawn_scene_flusher(
            &state.workspace,
            state.self_writes.clone(),
            state.shutdown_rx.clone(),
            flusher_stop,
        );
        let scene_reconciler = path_gate::session::spawn_scene_reconciler(
            &state.workspace,
            state.index_events_tx.subscribe(),
            state.shutdown_rx.clone(),
        );
        task_handles.extend([doc_flusher, doc_reconciler, scene_flusher, scene_reconciler]);
    }
    // Nest under the prefix so `--prefix=/foo` makes every existing
    // route reachable at `/foo<route>` without changing any handler.
    // axum strips the prefix from the inner URI, so handlers continue
    // to see paths starting with `/api`, `/ws`, etc.
    let inner = path_gate::host::tenant_router(&state, &tenant);
    let app = if config.prefix.is_empty() {
        inner
    } else {
        Router::new().nest(&config.prefix, inner)
    };
    let tasks =
        chan_library::TenantTaskOwner::with_stop(shutdown_tx.clone(), task_handles, tenant_stop);

    Ok(AppArtifacts {
        app,
        token,
        last_activity,
        shutdown: TenantShutdown(tenant_workspace),
        tasks,
        bulk_transfer,
        prefix,
        mcp_bridge,
        control_socket,
        terminal_sessions: terminal_sessions_handle,
        state,
        shutdown_tx,
    })
}

/// Whether this host platform can serve the standalone Files application:
/// POSIX with a canonical, UTF-8 `$HOME` directory. Construction is the real
/// gate: `construct_standalone_files` calls this and can still fail after it,
/// and every mint path reads the constructed state, so a `true` here is not a
/// promise.
fn standalone_files_supported() -> bool {
    #[cfg(not(unix))]
    {
        false
    }
    #[cfg(unix)]
    {
        let Some(home) = dirs::home_dir() else {
            return false;
        };
        let Ok(canon) = home.canonicalize() else {
            return false;
        };
        canon.is_absolute() && canon.to_str().is_some() && canon.is_dir()
    }
}

/// Construct the standalone Files bundle for a shared terminal tenant:
/// the `/`-rooted capability with canonical `$HOME` as the start
/// directory, the mutation-attribution bus, the scoped watch manager
/// producing this tenant's `fs` frames, and (when the embedder injected a
/// store root) the per-library draft store. `None` on unsupported
/// platforms or any construction failure; the tenant then serves
/// terminals only. A DRAFTS failure disables drafts alone, never Files.
fn construct_standalone_files(
    library: &Library,
    scope_registry: &Arc<bus::ScopeRegistry>,
    drafts_store_root: Option<&std::path::Path>,
) -> Option<Arc<crate::state::StandaloneFilesState>> {
    if !standalone_files_supported() {
        return None;
    }
    let home = dirs::home_dir()?;
    let fs = match chan_workspace::MiniWorkspace::open(
        std::path::Path::new("/"),
        &home,
        library.transfer_max_bytes(),
    ) {
        Ok(fs) => Arc::new(fs),
        Err(error) => {
            tracing::warn!(%error, "standalone files state unavailable; serving terminals only");
            return None;
        }
    };
    let mutations = Arc::new(crate::standalone_mutations::StandaloneMutationBus::new(
        scope_registry.clone(),
    ));
    let watcher = match crate::standalone_watch::ScopedWatchManager::spawn(
        Arc::new(MiniScopeResolver(fs.clone())),
        scope_registry.clone(),
        mutations.clone(),
    ) {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!(%error, "standalone files watcher unavailable; serving terminals only");
            return None;
        }
    };
    let drafts = drafts_store_root.and_then(|root| {
        let store = match chan_workspace::DraftStore::open(root) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(%error, "draft store unavailable; serving files without drafts");
                return None;
            }
        };
        // The wire prefix is how the SPA reads and edits draft content
        // over the existing /api/fs lanes. A store the capability root
        // cannot express (a symlinked CHAN_HOME, say) must degrade to
        // no-drafts rather than serve paths the symlink-inert facade
        // will refuse.
        let Some(wire_root) = fs.wire_path_from_absolute(store.drafts_dir()) else {
            tracing::warn!(
                store = %store.drafts_dir().display(),
                "draft store is not expressible as a wire path; serving files without drafts"
            );
            return None;
        };
        Some(Arc::new(crate::state::StandaloneDrafts {
            store,
            wire_root,
        }))
    });
    Some(Arc::new(crate::state::StandaloneFilesState {
        fs,
        watcher,
        mutations,
        drafts,
    }))
}

#[async_trait::async_trait]
impl chan_library::TenantBuilder for PhoneRouteBuilder {
    async fn build_workspace(
        &self,
        _library: Library,
        _workspace: Arc<Workspace>,
        _config: &ServeConfig,
        _desktop: DesktopBridge,
        _unserve: chan_library::UnserveMode,
        _control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        Err(Error::Config(
            "local workspaces are unavailable on mobile".into(),
        ))
    }

    async fn build_terminal(
        &self,
        _library: Library,
        _config: &ServeConfig,
        _desktop: DesktopBridge,
        _unserve: chan_library::UnserveMode,
        _options: chan_library::TerminalTenantOptions,
        _control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        Err(Error::Config(
            "local terminals are unavailable on mobile".into(),
        ))
    }

    fn settle_recovery_records(&self, store: &chan_workspace::SidecarStore) {
        settle_recovery_records(store);
    }
}

#[async_trait::async_trait]
impl chan_library::TenantBuilder for RouteLayer {
    async fn build_workspace(
        &self,
        library: Library,
        workspace: Arc<Workspace>,
        config: &ServeConfig,
        desktop: DesktopBridge,
        unserve: chan_library::UnserveMode,
        control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        let artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Workspace {
                    workspace,
                    extension_catalog: self.extension_catalog.clone(),
                },
                desktop,
                unserve,
                control_identity,
                bulk_transfer: self.bulk_transfer.clone(),
                client_sessions: self.client_sessions.clone(),
            },
            config,
        )
        .await?;
        self.config_watch.add(&artifacts.state);
        Ok(into_tenant_artifacts(artifacts))
    }

    async fn build_terminal(
        &self,
        library: Library,
        config: &ServeConfig,
        desktop: DesktopBridge,
        unserve: chan_library::UnserveMode,
        options: chan_library::TerminalTenantOptions,
        control_identity: Option<String>,
    ) -> Result<chan_library::TenantArtifacts, Error> {
        let artifacts = build_terminal_artifacts(options, config, |tenant| TenantBuild {
            library,
            tenant,
            desktop,
            unserve,
            control_identity,
            bulk_transfer: self.bulk_transfer.clone(),
            client_sessions: self.client_sessions.clone(),
        })
        .await?;
        self.config_watch.add(&artifacts.state);
        Ok(into_tenant_artifacts(artifacts))
    }

    fn settle_recovery_records(&self, store: &chan_workspace::SidecarStore) {
        settle_recovery_records(store);
    }
}

/// Reduce a route-layer `AppArtifacts` to the host-facing `TenantArtifacts`:
/// surface what the host routes / reconciles / tears down with, and stash the
/// rest (MCP bridge, control socket, and the AppState the router owns) in the
/// opaque keepalive. The task owner remains explicit so the host can join it
/// before clearing the workspace cell.
fn into_tenant_artifacts(a: AppArtifacts) -> chan_library::TenantArtifacts {
    let AppArtifacts {
        app,
        token,
        last_activity,
        shutdown: _,
        tasks,
        bulk_transfer,
        prefix,
        mcp_bridge,
        control_socket,
        terminal_sessions,
        state,
        shutdown_tx: _,
    } = a;
    let window_presence = state.window_presence.clone();
    // The SAME Arc the AppState holds, so the `/ws` route's transfer updates
    // and the host's close-guard query read one shared count (mirror presence).
    let window_transfers = state.window_transfers.clone();
    // The SAME registry the `/ws` pump drives, so the host reads this tenant's
    // leader and installs the watch-feed change signal on it (mirror presence).
    let session_registry = state.session_registry.clone();
    // The SAME broadcast channel the `/ws` pump forwards, so the host can send a
    // targeted window_command teardown frame to a window's socket.
    let events_tx = state.events_tx.clone();
    let cell: Arc<dyn chan_library::WorkspaceCellHandle> = Arc::new(CellHandle {
        cell: state.workspace.cell.clone(),
        state: Arc::downgrade(&state),
    });
    chan_library::TenantArtifacts {
        app,
        token,
        terminal_sessions,
        tasks,
        prefix,
        window_presence,
        window_transfers,
        session_registry,
        // The SAME map this tenant's `/ws` handler drains, so a frame parked
        // for a just-minted window reaches the socket that window opens.
        pending_window_commands: state.pending_window_commands.clone(),
        // Installed only by a tenant that constructed a filesystem surface, so
        // its presence is what tells the host this host can route an escaping
        // `cs open` at all.
        standalone_files: state.standalone_files.clone().map(|files| {
            Arc::new(crate::control_socket::StandaloneFilesResolver(files))
                as Arc<dyn chan_library::StandaloneFiles>
        }),
        events_tx,
        cell,
        // `bulk_transfer` rides here as the tenant's lane lifetime: the host
        // drops this box when it unmounts the tenant, which is what releases
        // the hosted process lane once its last tenant is gone.
        keepalive: Box::new((
            last_activity,
            mcp_bridge,
            control_socket,
            state,
            bulk_transfer,
        )),
    }
}

/// Spawn the listener, build the router, and serve forever.
/// Returns when the server stops (e.g. on SIGINT).
///
/// `library` is held alongside `workspace` so handlers that mutate
/// the registry (rename, etc.) operate against the same state the
/// CLI sees. Both are `Arc`-able and cheap to clone.
pub async fn serve(
    library: Library,
    workspace: Arc<Workspace>,
    config: ServeConfig,
) -> Result<(), Error> {
    // Boot-timing anchor: the listener bind is the first observable step, and
    // the gap from here to the "ready" URL below is the cold-boot latency that
    // a large workspace stresses. Logged so a slow boot can be attributed to
    // the bind vs. the router build vs. the watcher registration.
    let boot_t0 = Instant::now();
    let listener = TcpListener::bind(config.addr).await?;
    let addr = listener.local_addr()?;
    tracing::debug!(
        t_listener_ms = boot_t0.elapsed().as_millis() as u64,
        "boot: listener bound"
    );
    let extension_runtime = ExtensionRuntime::start().await;
    // Standalone `chan serve`: no desktop attached, so no window-ops
    // bridge and an empty (unwritten) title map. No stable control
    // identity either -- a window-spawned serve's control socket dies
    // with the process by design.
    let artifacts = build_tenant_app(
        TenantBuild {
            library,
            tenant: TenantKind::Workspace {
                workspace,
                extension_catalog: extension_runtime.catalog(),
            },
            desktop: crate::desktop_window_ops::DesktopBridge::default(),
            unserve: chan_library::UnserveMode::Standalone,
            control_identity: None,
            // A standalone serve is its own process, so it owns its own lane
            // rather than sharing a host's.
            bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
            client_sessions: chan_library::client_sessions::ClientSessions::new(),
        },
        &config,
    )
    .await?;
    crate::serve_tenant(
        listener,
        addr,
        boot_t0,
        extension_runtime,
        artifacts,
        config,
    )
    .await
}

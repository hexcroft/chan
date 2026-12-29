//! HTTP + WebSocket surface for chan.
//!
//! Wraps `chan-workspace`'s Library / Workspace handles in axum routes,
//! gates every `/api/*` route behind a persisted bearer token,
//! exposes a watcher WebSocket, and serves the embedded
//! frontend.
//!
//! Auth: every `/api/*` route is gated by a bearer token. A workspace's
//! token is persisted at `~/.chan/workspaces/<metadata_key>/tokens/token`
//! (mode 0600 on Unix) so a `cargo build && chan serve` cycle does not
//! invalidate the browser's cached sessionStorage token. Clients pass it as
//! `?t=TOKEN` query string or `Authorization: Bearer TOKEN` header.
//! Pass `--no-token` to disable; loopback bind is the only check
//! left in that mode (test / desktop-shell only).

#![forbid(unsafe_code)]

mod app_query;
mod atomic_file;
mod auth;
pub mod bulk_transfer;
mod bus;
mod client_connections;
mod config;
mod config_watch;
mod control_socket;
#[cfg(all(test, unix))]
mod control_socket_diagnostics_tests;
mod devserver;
/// Devserver management-API wire contract (HTTP/JSON), public so a
/// chan-desktop client and the server build against the exact shapes.
pub mod devserver_api;
pub mod devserver_gateway;
/// CLI-to-devserver workspace-registration RPC over per-instance Unix sockets
/// or Windows named pipes in a well-known per-user namespace. Public so the
/// `chan` CLI (client) and the devserver (listener) share it; both depend on
/// chan-server.
pub mod devserver_handoff;
mod disk_echo;
mod embed_seed;
mod error;
mod extensions;
mod extract;
/// CLI-to-desktop workspace handoff over a well-known per-user Unix socket or Windows named pipe.
/// Public so both the `chan` CLI (client) and `chan-desktop`
/// (listener) consume it; both already depend on chan-server.
pub mod handoff;
mod handover_bus;
#[cfg(all(test, unix))]
mod host_release_test_support;
#[cfg(unix)]
mod local_socket;
mod mcp_bridge;
pub mod metrics;
mod path_gate;
mod path_locks;
mod preferences;
#[cfg(test)]
mod refusal_check;
mod round_trip_bus;
mod route_authority;
mod routes;
mod self_writes;
mod session_roster;
mod signal;
mod standalone_mutations;
mod standalone_watch;
mod state;
mod static_assets;
mod store;
mod stream_bridge;
mod submit_config;
mod survey;
mod terminal_blob;
mod tunnel_guard;
mod util;
mod window_bus;
mod wireguard_connector;

/// Console-free background helpers for the desktop and in-process server.
pub use chan_library::background_command;
/// The settings clamp of `terminal.background_opacity`, for an embedder that
/// announces the value it reads or stores through `ServerConfig`.
pub use config::clamp_terminal_background_opacity;
pub use config::ServerConfig;
/// The bounds of `terminal.background_opacity`, for an embedder that writes
/// the file the way `chan config set` does and clamps as the settings route
/// clamps.
pub use config::{TERMINAL_BACKGROUND_OPACITY_MAX, TERMINAL_BACKGROUND_OPACITY_MIN};
pub use config_watch::ServerConfigHook;
// Desktop window-ops, window presence, the title map and the connection
// reading live in chan-library.
// chan-desktop depends on chan-server and not on chan-library, so the public
// types are reachable here; the modules are re-exported crate-wide so the
// route layer names them through `crate::`.
pub use chan_library::connection_reading;
pub use chan_library::desktop_window_ops::{
    CloseOpPolicy, CloseOutcome, DesktopBridge, DesktopWindowOp, DesktopWindowSender,
    NewWindowKind, SetWorkspaceOnOutcome, WireguardKeyOutcome, NO_DESKTOP,
};
pub use chan_library::terminal_sessions::TerminalExit;
/// AppImage environment policy for CLI and desktop child commands: host
/// programs get the terminal scrub; new AppImage launches get the hand-down.
pub use chan_library::terminal_sessions::{
    appimage_host_var, clear_appimage_command_env, hand_appimage_host_env, own_appimage,
    own_apprun_value, without_apprun_blocks, without_foreign_apprun_blocks, APPRUN_SEARCH_PATHS,
    CLI_REEXEC_MARKER, GUI_STACK_REEXEC_LIBRARY, GUI_STACK_REEXEC_MARKER, GUI_STACK_REEXEC_MARKERS,
};
pub use chan_library::terminal_sessions::{
    TmuxOrigin, TmuxRequest, TmuxRequestError, TmuxSessionStatus, TmuxWindowStatus,
};
/// Re-export the single-sourced shell resolver so the desktop (which deps
/// chan-server, not chan-library directly) can call `chan_server::user_shell()`
/// for its PATH-harvest helper. Unix-only, matching the chan-library gate.
#[cfg(unix)]
pub use chan_library::user_shell;
pub use chan_library::window_titles::{SharedWindowTitles, WindowMeta, WindowTitles};
pub use chan_library::windows::{
    window_title, window_title_on_machine, CreateWindow, NativeTerminalClaim, NativeTerminalExit,
    TmuxConnectionRecord, TmuxWindowMark, WindowKind, WindowOrigin, WindowRecord, WindowSet,
};
pub use chan_library::TenantProgram;
pub(crate) use chan_library::{
    desktop_window_ops, session_presence, window_presence, window_titles, window_transfers,
};
pub use chan_library::{
    is_unmanaged_window_label, ConnectionFace, ConnectionHealth, DevserverEntry,
    DevserverFeedSource, DevserverInput, DevserverRegistry, DevserverStatus, DiscardPolicy,
    DiscardWindowOutcome, ExpectedControlTenant, GatewayEntry, GatewayInput, GatewayRegistry,
    GatewayStatus, HostedWorkspace, LauncherWorkspace, LocalColorStore, LocalThemeStore,
    PersistedWorkspace, ReapControlWindowOutcome, ResolvedWindowTarget, WindowOwner,
    WireguardIngressStatus, WorkspaceHost, WorkspaceLifecycleOutcome, WorkspaceOverlay,
    WorkspaceStatus, CONNECTION_SAMPLE_CAP, WIREGUARD_NOT_OFFERED,
};
pub use devserver::{
    persisted_devserver_port, persisted_devserver_token, rotate_persisted_devserver_token,
    run_devserver, spawn_root_health_probe, DevserverConfig, DevserverTunnel, DevserverWireguard,
    DEVSERVER_TOKEN_MARKER, DEVSERVER_TOKEN_MAX_AGE_SECS, ROOT_HEALTH_PROBE_INTERVAL,
    WORKSPACE_MOUNT_TIMEOUT,
};
pub use devserver_gateway::{EnrolledIngress, EnrolledWireguard, PersistedGatewayEnrollment};
pub use error::{mount_timed_out, Error, WORKSPACE_OPEN_ELSEWHERE, WORKSPACE_STILL_RELEASING};
pub use extensions::{ExtensionRuntime, EXTENSION_HANDSHAKE_MARKER};
pub use mcp_bridge::run_stdio_proxy as run_mcp_stdio_proxy;
pub use path_gate::host::{serve, settle_recovery_records};
pub use path_gate::read::build_fs_graph;
pub use preferences::{
    BrowserSidePanes, EditorPrefs, EditorTheme, GraphColorMode, GraphColorPrefs, GraphPalette,
    HybridSurfaceThemes, LineSpacing, PaneWidths, ShortcutOverride, SurfaceThemeChoice,
    TerminalColorMode, TerminalColorPrefs, TerminalContrast, TerminalCustomColors, ThemeChoice,
    EDITOR_FONT_SIZE_MAX, EDITOR_FONT_SIZE_MIN,
};
pub use routes::{
    answers_unsaved_text, removal_refusal_sentence, unsaved_text_words, unwritten_text_sentence,
};
/// Build identity for the process. chan-server is a library, so the id belongs
/// to the binary that links it: that binary's build script stamps it and
/// declares it here at startup, and every health surface reports it.
pub use routes::{build_id, set_build_id};
pub use routes::{FsGraphResponse, FsGraphScope};

use crate::terminal_sessions::ControlSocketEnv;
use path_gate::host::AppArtifacts;
#[cfg(test)]
pub(crate) use path_gate::host::{
    build_app, build_tenant_app, into_tenant_artifacts, standalone_files_supported, TenantBuild,
    TenantKind,
};
use signal::{graceful_serve, spawn_idle_watcher};
#[cfg(test)]
use state::AppState;
// The terminal-session registry lives in chan-library. Re-export it at the
// crate root so the route layer reaches it as `crate::terminal_sessions::…`.
pub(crate) use chan_library::terminal_sessions;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
use axum::Router;
use chan_workspace::{ProgressCallback, ProgressEvent, ProgressStage};
use tokio::net::TcpListener;

/// Both tenant routers hide extension path capabilities and query bearers
/// from the request span through the redacting formatter.
fn redacted_request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        uri = %crate::routes::loggable_uri(request.uri()),
        version = ?request.version(),
    )
}

// `ServeConfig` / `ServeHandle` / `sanitize_prefix` live in chan-library (the
// host lifecycle + tenant builder take them). Re-exported so the route layer,
// the devserver, and the `chan` binary name them through `crate::` /
// `chan_server::` without depending on chan-library.
//
// `allocate_workspace_prefix` and `registered_workspace_prefix` are re-exported
// for the same reason: chan-desktop depends on chan-server but not on
// chan-library, and it needs the one authoritative `{slug}-{8hex}` computation
// to resolve a workspace id a client sent. Recomputing that string in the shell
// would make a fourth copy of an algorithm that must stay byte-identical, and a
// drift would surface as a workspace that cannot be opened rather than as a
// build failure.
pub use chan_library::{
    allocate_workspace_prefix, registered_workspace_prefix, sanitize_prefix, ServeConfig,
    ServeHandle,
};

/// Combine the `open_browser` config flag with the `BROWSER` env
/// var. Returns false if the flag is off or if `BROWSER` is set to
/// an empty string. The empty-string case is a Unix convention
/// (python's `webbrowser`, several CLIs) for "I have no browser;
/// don't try". A non-empty `BROWSER` falls through to the platform
/// opener, which honors it only if that opener reads `BROWSER`
/// (`open` 5.x ignores it for http/https URLs unless the resolved
/// launcher does, as `xdg-open`'s generic branch does).
fn should_open_browser(open_browser: bool) -> bool {
    if !open_browser {
        return false;
    }
    !matches!(std::env::var("BROWSER"), Ok(v) if v.is_empty())
}

/// Candidate commands that open `url` in the host's browser when `parent`
/// is an AppImage process's environment, each scrubbed to the terminal's
/// host environment; `None` otherwise, in which case callers keep their
/// platform opener. Candidates follow the `open` crate's order (`xdg-open`,
/// then `gio open` and the other fallbacks); callers spawn the first that
/// starts. Linux only: off an AppImage the platform opener runs.
#[cfg(target_os = "linux")]
pub fn appimage_browser_commands(
    url: &str,
    parent: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Option<Vec<std::process::Command>> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let parent: Vec<_> = parent.into_iter().collect();
    let is_appimage = ["APPDIR", "APPIMAGE"].iter().all(|name| {
        parent
            .iter()
            .any(|(key, value)| key == name && !value.is_empty())
    });
    if !is_appimage {
        return None;
    }
    let mut commands = open::commands(url);
    for command in &mut commands {
        command.env_clear().envs(parent.iter().cloned());
        clear_appimage_command_env(command, parent.iter().cloned());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
    }
    Some(commands)
}

/// Open the serve URL in the host's browser: the scrubbed `open`-crate
/// candidates under a Linux AppImage, the platform opener otherwise.
/// Best-effort; the caller logs the error and keeps serving.
#[cfg(target_os = "linux")]
fn open_browser(url: &str) -> Result<(), String> {
    if let Some(commands) = appimage_browser_commands(url, std::env::vars_os()) {
        let mut tried: Vec<String> = Vec::new();
        for mut command in commands {
            tried.push(command.get_program().to_string_lossy().into_owned());
            if let Ok(mut child) = command.spawn() {
                let _ = std::thread::Builder::new().spawn(move || drop(child.wait()));
                return Ok(());
            }
        }
        return Err(format!(
            "could not start browser launcher (tried {})",
            tried.join(", ")
        ));
    }
    open::that_detached(url).map_err(|error| format!("could not open browser: {error}"))
}

/// Open the serve URL in the host's browser: the platform opener.
#[cfg(not(target_os = "linux"))]
fn open_browser(url: &str) -> Result<(), String> {
    open::that_detached(url).map_err(|error| format!("could not open browser: {error}"))
}

#[cfg(all(test, target_os = "linux"))]
mod serve_browser_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    fn browser_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let mount = temp.path().join("mount");
        let bundled_bin = mount.join("usr/bin");
        let host_bin = temp.path().join("host bin");
        std::fs::create_dir_all(&bundled_bin).unwrap();
        std::fs::create_dir_all(&host_bin).unwrap();
        (temp, bundled_bin, host_bin)
    }

    fn write_launcher(directory: &std::path::Path, name: &str, script: &str) {
        let path = directory.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn appimage_parent(
        mount: &std::path::Path,
        bundled_bin: &std::path::Path,
        host_bin: &std::path::Path,
    ) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        use std::ffi::OsString;
        // Reduced from the O*10 E / O*10 H X*10 E blocks the terminal scrub
        // pins in platform.rs (`a_host_command_gets_the_terminal_scrub`,
        // `a_host_command_scrubs_both_apprun_library_shapes`): one mount
        // entry plus a trailing empty entry exercises the same rules here.
        let mut parent: Vec<(OsString, OsString)> = Vec::new();
        parent.push(("APPDIR".into(), mount.as_os_str().to_os_string()));
        parent.push((
            "APPIMAGE".into(),
            mount.with_file_name("Chan.AppImage").into_os_string(),
        ));
        parent.push((
            "PATH".into(),
            std::env::join_paths([bundled_bin, host_bin]).unwrap(),
        ));
        parent.push(("PYTHONHOME".into(), mount.join("usr").into_os_string()));
        parent.push((
            "LD_LIBRARY_PATH".into(),
            format!("{}/usr/lib:", mount.display()).into(),
        ));
        parent.push(("GDK_BACKEND".into(), "x11".into()));
        parent.push((
            "GTK_THEME".into(),
            mount.join("usr/share/themes/Bundle").into_os_string(),
        ));
        parent
    }

    fn own_pgid() -> String {
        let stat = std::fs::read_to_string("/proc/self/stat").expect("read the test process stat");
        let (_, fields) = stat.rsplit_once(") ").expect("stat command field closes");
        let group = fields
            .split_whitespace()
            .nth(2)
            .expect("stat process group");
        assert!(group.parse::<u32>().expect("numeric process group") > 0);
        group.to_string()
    }

    /// Spawn the first candidate that starts, as the serve site does.
    fn spawn_first_available(commands: Vec<std::process::Command>) -> Option<std::process::Output> {
        for mut command in commands {
            if let Ok(output) = command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
            {
                return Some(output);
            }
        }
        None
    }

    #[test]
    fn serve_browser_command_uses_the_terminal_scrub() {
        let (_temp, bundled_bin, host_bin) = browser_fixture();
        let mount = bundled_bin
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        write_launcher(&bundled_bin, "xdg-open", "#!/bin/sh\nexit 91\n");
        write_launcher(
            &host_bin,
            "xdg-open",
            "#!/bin/sh\n[ \"$#\" = 1 ] || exit 92\n[ -z \"${APPDIR+x}${APPIMAGE+x}${PYTHONHOME+x}${LD_LIBRARY_PATH+x}${GDK_BACKEND+x}${GTK_THEME+x}\" ] || exit 93\ntarget=$1;read -r line </proc/self/stat;line=${line#*) };set -- $line\nprintf '%s pgid=%s' \"$target\" \"$3\"\n",
        );
        let url = "https://example.com/path?q=a%20b&other=x#part";
        let parent = appimage_parent(&mount, &bundled_bin, &host_bin);
        let commands =
            appimage_browser_commands(url, parent).expect("AppImage parent yields commands");
        assert_eq!(
            commands
                .first()
                .expect("at least one candidate")
                .get_program(),
            std::ffi::OsStr::new("xdg-open")
        );
        let output = spawn_first_available(commands).expect("a launcher starts");
        assert!(output.status.success(), "{output:?}");
        let printed = String::from_utf8_lossy(&output.stdout);
        let (echoed, pgid) = printed
            .rsplit_once(" pgid=")
            .expect("stand-in prints its process group");
        assert_eq!(echoed, url);
        assert_ne!(
            pgid.trim(),
            own_pgid(),
            "launcher left the test's process group"
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn serve_browser_falls_back_past_a_missing_launcher() {
        let (_temp, bundled_bin, host_bin) = browser_fixture();
        let mount = bundled_bin
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        write_launcher(&bundled_bin, "xdg-open", "#!/bin/sh\nexit 91\n");
        write_launcher(
            &host_bin,
            "gio",
            "#!/bin/sh\nprintf 'gio-open %s %s' \"$1\" \"$2\"\n",
        );
        let url = "https://example.com/";
        let parent = appimage_parent(&mount, &bundled_bin, &host_bin);
        let commands =
            appimage_browser_commands(url, parent).expect("AppImage parent yields commands");
        assert!(commands
            .iter()
            .any(|command| { command.get_program() == std::ffi::OsStr::new("gio") }));
        let output = spawn_first_available(commands).expect("a fallback starts");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, format!("gio-open open {url}").into_bytes());
    }

    #[test]
    fn serve_browser_is_absent_off_an_appimage() {
        let parent: Vec<(std::ffi::OsString, std::ffi::OsString)> =
            vec![("PATH".into(), "/usr/bin:/bin".into())];
        let url = "https://example.com/";
        assert!(appimage_browser_commands(url, parent).is_none());
    }
}

/// Fan one `ProgressEvent` out to several sinks. Used by the tenant builder
/// ([`path_gate::host`]) to tee the indexer's progress to both the WebSocket
/// broadcast (the web UI's indexer pill) and stderr (so a foreground `chan
/// serve` on a large tree isn't silent).
struct TeeProgress(Vec<Arc<dyn ProgressCallback>>);

impl ProgressCallback for TeeProgress {
    fn on_progress(&self, event: ProgressEvent) {
        for sink in &self.0 {
            sink.on_progress(event.clone());
        }
    }
}

/// Don't surface a single stderr line until the initial build has been
/// running this long: a small or already-warm workspace indexes in a
/// blink and should stay silent. Only a genuinely long build (the
/// large-tree case) crosses this threshold and starts streaming.
const STDERR_PROGRESS_MIN_ELAPSED: Duration = Duration::from_millis(800);
/// Minimum spacing between stderr progress lines once they start, so a
/// fast index loop emits a readable trickle rather than a flood.
const STDERR_PROGRESS_INTERVAL: Duration = Duration::from_millis(750);

/// Concise indexing progress on stderr for a cold-start `chan serve`.
/// The launch URL is printed immediately (the server is usable at
/// once); these lines stream underneath it so the user can see what
/// chan is doing on a large tree. Self-gates on elapsed time so fast
/// builds print nothing, and throttles once active.
struct StderrIndexProgress {
    verbose: bool,
    started: Instant,
    last_emit: Mutex<Option<Instant>>,
}

impl ProgressCallback for StderrIndexProgress {
    fn on_progress(&self, event: ProgressEvent) {
        let now = Instant::now();
        if now.duration_since(self.started) < STDERR_PROGRESS_MIN_ELAPSED {
            return;
        }
        {
            let mut last = self.last_emit.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = *last {
                if now.duration_since(prev) < STDERR_PROGRESS_INTERVAL {
                    return;
                }
            }
            *last = Some(now);
        }
        eprintln!("{}", format_index_progress(&event, self.verbose));
    }
}

/// One concise stderr line for an indexing `ProgressEvent`. Phase +
/// counts (+ percent / ETA when known); `--verbose` appends the
/// current item label.
fn format_index_progress(event: &ProgressEvent, verbose: bool) -> String {
    let pct = match event.current.saturating_mul(100).checked_div(event.total) {
        Some(p) => format!(" ({p}%)"),
        None => String::new(),
    };
    let mut line = match event.stage {
        ProgressStage::GraphRebuild => {
            format!(
                "chan: building graph {}/{}{pct}",
                event.current, event.total
            )
        }
        ProgressStage::IndexFile => {
            format!(
                "chan: indexing {}/{} files{pct}",
                event.current, event.total
            )
        }
        ProgressStage::EmbedBatch => format!("chan: embedding ({} chunks)", event.current),
        ProgressStage::ModelLoad => "chan: loading embedding model".to_string(),
        ProgressStage::Heartbeat => {
            format!("chan: {}", event.label.as_deref().unwrap_or("indexing"))
        }
        ProgressStage::RenameRewrite => {
            format!("chan: rewriting links {}/{}", event.current, event.total)
        }
        ProgressStage::Import => format!("chan: importing {}/{}", event.current, event.total),
        ProgressStage::Reset => {
            format!("chan: resetting {}", event.label.as_deref().unwrap_or(""))
        }
    };
    if let Some(secs) = event.eta_secs {
        line.push_str(&format!(", ~{secs}s left"));
    }
    if verbose {
        if let Some(label) = &event.label {
            line.push_str("  ");
            line.push_str(label);
        }
    }
    line
}

/// Prime shell-profile discovery on a blocking task at server-build time so command discovery cannot block an async request worker. Also prime the default-shell cache on Windows, where resolution may spawn a process. Shell-profile priming is scheduled on every platform.
fn prime_terminal_shell() {
    // Detached on purpose: the blocking prime runs to completion on the
    // blocking pool regardless of the dropped handle (spawn_blocking is not
    // cancellable), and we never need its result -- the warm cache is read
    // later through the `OnceLock`. `drop` rather than `let _` keeps clippy's
    // `let_underscore_future` happy.

    // Shell-profile discovery shells out to `where`/`reg`/`git` on Windows and
    // is empty elsewhere, so the block-the-tokio-worker hazard is Windows-only
    // -- but the prime stays unconditional: the cost off Windows is one
    // immediately-returning task, and a platform gate here would be a second
    // place to keep in step with `shell_profiles::discover`.
    drop(tokio::task::spawn_blocking(
        crate::terminal_sessions::shell_profiles::prime_shell_profiles,
    ));
    #[cfg(windows)]
    {
        drop(tokio::task::spawn_blocking(
            crate::terminal_sessions::prime_windows_shell,
        ));
    }
}

/// Bind the tenant's control socket: a path stable across server restarts
/// (with the no-clobber takeover) when the host installed a control identity
/// (the devserver), else the pid-scoped fresh-per-process path. A bind
/// failure supplies its diagnostic to new shells instead of a socket path,
/// without failing the tenant.
fn start_control_socket(
    control_identity: Option<&str>,
    prefix: &str,
    ctx: control_socket::ControlSocketCtx,
) -> (ControlSocketEnv, Option<control_socket::ControlHandle>) {
    let (path, bound) = match control_identity {
        Some(identity) => {
            let path = control_socket::stable_socket_path(identity, prefix);
            let bound = control_socket::start_stable(path.clone(), ctx);
            (path, bound)
        }
        None => {
            let path = control_socket::pick_socket_path();
            let bound = control_socket::start(path.clone(), ctx);
            (path, bound)
        }
    };
    match bound {
        Ok(handle) => {
            if handle.socket_path().to_str().is_none() {
                tracing::warn!(
                    "control socket bound at {:?}, which is not UTF-8 and cannot be exported; \
                     this tenant's terminals get no CHAN_CONTROL_SOCKET; cs cannot reach this server",
                    handle.socket_path(),
                );
            }
            (
                ControlSocketEnv::Bound(handle.socket_path().to_path_buf()),
                Some(handle),
            )
        }
        Err(e) => {
            let detail = format!(
                "control socket bind failed at {}{}: {e}",
                path.display(),
                control_socket::socket_path_length_hint(&path, &e),
            );
            tracing::warn!(
                "{detail}; this tenant's terminals get no \
                 CHAN_CONTROL_SOCKET; cs cannot reach this server"
            );
            (ControlSocketEnv::Failed(detail), None)
        }
    }
}

fn load_editor_prefs() -> EditorPrefs {
    EditorPrefs::load().unwrap_or_else(|e| {
        tracing::warn!("malformed editor preferences, falling back to defaults: {e}");
        EditorPrefs::default()
    })
}

/// Watch-scope validation over the standalone capability root: the
/// registry's raw client strings resolve through `MiniWorkspace` before
/// any OS watch is attached.
pub(crate) struct MiniScopeResolver(pub(crate) Arc<chan_workspace::MiniWorkspace>);

impl crate::standalone_watch::WatchScopeResolver for MiniScopeResolver {
    fn resolve_dir(&self, rel: &str) -> Result<std::path::PathBuf, String> {
        self.0.resolve_directory(rel).map_err(|e| e.to_string())
    }
}

/// The body limit of `POST /api/fs` on both routers. The route takes a new
/// file's text as a JSON string, and JSON escaping spends up to 6 bytes on
/// one byte of text (`\u0001`), so a text the route accepts by size
/// ([`chan_workspace::TEXT_WRITE_LIMIT`], 2 MiB) can arrive in a body of
/// 12 MiB plus its envelope. 16 MiB holds that worst case, where axum's
/// 2 MiB default would refuse the request before the handler reads it.
const FS_CREATE_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// The body limit of `POST /api/doc/sync`, inclusive. A sync carries one
/// socket `push`, whose inserted text arrives as JSON strings, and JSON
/// escaping spends up to 6 bytes on one byte of text, where axum's 2 MiB
/// default would refuse a push a socket takes. A page splits its edits into
/// pushes at update boundaries to stay under it.
const DOC_SYNC_BODY_LIMIT: usize = 64 * 1024 * 1024;

/// The terminal tenant's router as a test builds it
/// ([`path_gate::host::tenant_router`] is what a tenant serves).
#[cfg(test)]
fn terminal_router(state: Arc<AppState>) -> Router {
    path_gate::host::test_terminal_router(&state)
}

/// chan-server's implementation of chan-library's tenant-construction boundary.
/// `WorkspaceHost` holds an `Arc<dyn TenantBuilder>` and calls these to mount a
/// tenant; they wrap the tenant builder in [`path_gate::host`] and adapt the
/// route-layer `AppArtifacts` to the host-facing `TenantArtifacts`.
pub(crate) struct RouteLayer {
    client_sessions: Arc<chan_library::client_sessions::ClientSessions>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
    /// One lane for the whole hosted process, shared into every workspace and
    /// terminal tenant this builder mounts. The bound is process-wide, so a
    /// second mounted workspace must not get a second allocation.
    bulk_transfer: Arc<crate::bulk_transfer::BulkTransferLane>,
    /// One config watch for every tenant this builder mounts, so a settings
    /// write in one tenant's window, or an edit outside chan, reaches the
    /// windows of all of them.
    config_watch: config_watch::ConfigWatch,
}

/// The route layer's tenant constructor, as an `Arc<dyn TenantBuilder>` for a
/// `WorkspaceHost`. Embedders (the devserver, chan-desktop) pass this to
/// `WorkspaceHost::new`/`with_desktop_bridge` so the host builds tenants over
/// chan-server's routes without naming `RouteLayer`.
pub fn route_builder() -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(RouteLayer {
        extension_catalog: extensions::empty_catalog(),
        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
        config_watch: config_watch::ConfigWatch::new(),
    })
}

/// Give this process a private runtime directory for the control, MCP,
/// desktop handoff and devserver discovery sockets of every server it builds,
/// and for the sockets its clients look for. Crates that embed chan-server
/// (the desktop and the phone app) call this from their test helpers, so
/// servers their tests build never bind beside, or probe, the developer's
/// running chan; chan-server's own tests isolate themselves. Test code only:
/// the directory replaces `$XDG_RUNTIME_DIR` for the rest of the process. Does
/// nothing off unix, where endpoints are named pipes.
#[doc(hidden)]
pub fn isolate_test_runtime_dir() {
    #[cfg(unix)]
    chan_shell::isolate_runtime_dir_for_tests();
}

/// Phone hosts do not construct local workspace or terminal HTTP tenants.
pub fn phone_route_builder() -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(PhoneRouteBuilder {
        _config_watch: None,
    })
}

/// Keep the host config watch active even though no local tenant is constructed.
pub fn phone_route_builder_with_config_hook(
    hook: ServerConfigHook,
) -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(PhoneRouteBuilder {
        _config_watch: Some(config_watch::ConfigWatch::with_server_config_hook(hook)),
    })
}

struct PhoneRouteBuilder {
    _config_watch: Option<config_watch::ConfigWatch>,
}

/// Build workspace tenants over one process-owned extension runtime. The
/// devserver and chan-desktop use this form so every mounted workspace sees
/// the same catalog without spawning duplicate subprocesses.
pub fn route_builder_with_extensions(
    runtime: &ExtensionRuntime,
) -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(RouteLayer {
        extension_catalog: runtime.catalog(),
        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
        config_watch: config_watch::ConfigWatch::new(),
    })
}

/// Build tenants as [`route_builder_with_extensions`] does over `runtime`, or
/// as [`route_builder`] does without one, and hand every change of
/// `server.toml` on disk to `hook` as well. The watch starts with the builder
/// rather than with its first tenant, so chan-desktop sees a `chan config
/// set` made before any window is open.
pub fn route_builder_with_config_hook(
    runtime: Option<&ExtensionRuntime>,
    hook: ServerConfigHook,
) -> Arc<dyn chan_library::TenantBuilder> {
    Arc::new(RouteLayer {
        extension_catalog: runtime
            .map(ExtensionRuntime::catalog)
            .unwrap_or_else(extensions::empty_catalog),
        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
        client_sessions: chan_library::client_sessions::ClientSessions::new(),
        config_watch: config_watch::ConfigWatch::with_server_config_hook(hook),
    })
}

/// Install the local-disk library's window registry on chan-desktop's embedded
/// `host`: the persisted window set at `~/.chan/windows.json`, library id
/// `"local"`. The window feed has no data until a registry is installed; this is
/// the desktop's counterpart to the devserver's `~/.chan/devserver/windows.json`.
pub fn install_local_window_registry(host: &WorkspaceHost) {
    // Single chan-home authority so `CHAN_HOME` relocates the local window store.
    let store = chan_workspace::paths::config_dir().join("windows.json");
    host.install_window_registry(
        Arc::new(chan_library::windows::WindowRegistry::open(store)),
        "local".to_string(),
    );
}

/// Install the local-disk library's workspace on/off overlay on chan-desktop's
/// embedded `host`: the persisted on/off set at `~/.chan/workspaces.json`,
/// co-located with the window registry. The desktop's counterpart to the
/// devserver's `~/.chan/devserver/workspaces.json`; the boot path reads it to
/// re-serve the workspaces the user left on.
pub fn install_local_workspace_overlay(host: &WorkspaceHost) {
    // Single chan-home authority so `CHAN_HOME` relocates the local overlay store.
    let store = chan_workspace::paths::config_dir().join("workspaces.json");
    host.install_workspace_overlay(Arc::new(WorkspaceOverlay::open(store)));
}

/// Install the launcher SPA as the host's root fallback: the devserver/library
/// root `/` then serves `web-launcher` (and its `/api/library/*` data surface)
/// instead of 404ing. chan-desktop's loopback (`embedded.rs`) calls this once
/// after wrapping the host in an `Arc`. The headless devserver
/// (`build_devserver_app`) installs the same bundle through
/// `routes::installed_launcher_router`, with the mount admission its stop
/// refuses by, which this install leaves empty. The one launcher is reached on
/// every surface through the existing transparent proxy.
///
/// `bearer` gates `/api/library/*`: the desktop loopback passes its per-window
/// token. The devserver's separate router install passes its rotatable token.
/// Tunnel-origin requests bypass the local bearer only after the gateway proxy
/// authenticates the browser (the request carries a signed gateway assertion).
/// The static SPA shell is always public, so it loads before it holds the token.
///
/// `serve_addr` is the read-only/full discriminator AND the mount enabler for
/// workspace mutation:
///   - `Some(cell)` -- workspace add/on/off/rm is served, and the mount path
///     reads the listen address from the `OnceLock`. The embedder fills it
///     AFTER it binds (the install happens before the bind), so it is read at
///     request time, not install time. The desktop passes this cell here; the
///     devserver's separate router install passes its own cell, shared by its
///     tunnel and loopback callers.
///   - `None` -- a surface with nowhere to mount a workspace: mutation handlers
///     answer 403, and the SPA shell is served with the `readonly` hint so it
///     hides those controls.
pub fn install_launcher_root_fallback(
    host: &Arc<WorkspaceHost>,
    bearer: Option<routes::LauncherBearer>,
    serve_addr: Option<Arc<std::sync::OnceLock<std::net::SocketAddr>>>,
) {
    host.install_root_fallback(routes::installed_launcher_router(
        host, bearer, serve_addr, None, None, None,
    ));
}

/// Install the phone launcher with remote management, no local workspace routes,
/// and a private listener identity key. `proof_addr` follows a phone rebind.
/// Other launchers answer 404 on proof.
pub fn install_phone_launcher_root_fallback(
    host: &Arc<WorkspaceHost>,
    bearer: Option<routes::LauncherBearer>,
    serve_addr: Arc<std::sync::OnceLock<std::net::SocketAddr>>,
    listener_proof: Arc<[u8; 32]>,
    proof_addr: Arc<std::sync::RwLock<Option<std::net::SocketAddr>>>,
) {
    host.install_root_fallback(routes::installed_phone_launcher_router(
        host,
        bearer,
        serve_addr,
        listener_proof,
        proof_addr,
    ));
}

pub use routes::launcher_listener_proof_mac;

/// Request-extension marker inserted by the devserver's tunnel layer on every
/// request that arrived over the gateway tunnel (not the loopback bind). It
/// exists only with the caller devserver-proxy signed with this tunnel's
/// assertion key, and that caller is always a signed-in user: the owner or a
/// grantee, on a gateway session minted for the desktop app, a browser, or a
/// client the gateway did not state.
#[derive(Clone)]
pub(crate) struct TunnelOrigin {
    pub(crate) caller: chan_tunnel_proto::gateway_assertion::Claims,
}

impl TunnelOrigin {
    pub(crate) fn owner(&self) -> bool {
        self.caller.is_owner()
    }

    /// The owner, on a session minted for one of the owner's apps: the
    /// desktop app or a phone app. A client the gateway did not state is
    /// neither.
    pub(crate) fn owner_app(&self) -> bool {
        self.caller.is_owner_app()
    }
}

/// The standalone serve's run of the tenant [`serve`] built: the launch
/// URL, the config watch, the idle watcher and the reindex cancel at the
/// shutdown, the graceful drain of `listener`, then the tenant's tasks, the
/// extension runtime and the transfer lane.
async fn serve_tenant(
    listener: TcpListener,
    addr: std::net::SocketAddr,
    boot_t0: Instant,
    extension_runtime: ExtensionRuntime,
    mut artifacts: AppArtifacts,
    config: ServeConfig,
) -> Result<(), Error> {
    // External / CLI edits to the per-library config (`chan config`, a
    // hand-edit, a synced dotfile) refresh open windows, on top of the
    // PATCH path's push-on-write. Held for serve()'s lifetime; dropping it
    // stops the watch.
    let config_watch = config_watch::ConfigWatch::new();
    config_watch.add(&artifacts.state);
    let handle = ServeHandle {
        addr,
        prefix: config.prefix.clone(),
        token: artifacts.token.clone(),
    };
    let url = handle.launch_url();
    eprintln!("chan is ready:\n{url}");
    tracing::info!(
        t_url_ms = boot_t0.elapsed().as_millis() as u64,
        "boot: ready, URL printed"
    );
    if should_open_browser(config.open_browser) {
        // Best-effort: on a headless host (no launcher/no display)
        // this returns an error; log a NOTE and keep serving.
        if let Err(e) = open_browser(&url) {
            eprintln!("NOTE: could not open browser ({e}); visit the URL above.");
        }
    }

    let app = metrics::with_metrics(artifacts.app.clone());
    let last_activity = artifacts.last_activity.clone();

    // Single shutdown channel fed by both the idle-timeout watcher
    // (when --timeout is set) and SIGINT/SIGTERM. axum's
    // with_graceful_shutdown awaits a `changed()` on it, then stops
    // accepting new connections and drains in-flight ones. The
    // channel itself is created inside build_tenant_app so AppState (for
    // ws_pump and other long-lived handlers) shares the same signal.
    let signal_tx = artifacts.shutdown_tx.clone();

    if let Some(timeout) = config.idle_timeout {
        spawn_idle_watcher(timeout, last_activity.clone(), signal_tx.clone());
    }

    // The stop's side task. Its handle is dropped: the task ends at its
    // first read of the cell, or with the runtime.
    path_gate::session::cancel_reindex_at_shutdown(
        &artifacts.state.workspace,
        signal_tx.subscribe(),
    );

    #[cfg(all(test, unix))]
    host_release_test_support::ready(&artifacts, addr);
    // Shared drain: installs the signal watcher and bounds axum's drain.
    // Grace expiry returns to teardown on Unix and exits on Windows.
    let serve_result = graceful_serve(listener, app, signal_tx).await;
    artifacts.tasks.shutdown().await;
    // The editor sockets tell their pages what became of their text before
    // the process ends, within a short bound.
    let told = tokio::time::Instant::now() + chan_library::EDITOR_PAGES_EXIT_BOUND;
    if !artifacts.tasks.stop().pages_told_by(told).await {
        tracing::warn!("an editor socket had not finished telling its page at the exit's bound");
    }
    extension_runtime.shutdown().await;
    #[cfg(all(test, unix))]
    host_release_test_support::teardown();
    release_standalone_lane(artifacts.bulk_transfer, STANDALONE_LANE_RELEASE_BOUND).await;
    serve_result?;
    Ok(())
}

/// After HTTP, tenant and extension shutdown, wait at most `wait` for the
/// standalone lane's final release on a blocking thread. The CLI then exits
/// without waiting for unfinished transfers, which may leave partial files.
/// A panic or a dropped serve future before this call still drops inline;
/// a full blocking pool can keep the release from starting within the bound.
async fn release_standalone_lane(lane: Arc<bulk_transfer::BulkTransferLane>, wait: Duration) {
    #[cfg(all(test, unix))]
    let released = host_release_test_support::take_release_observer();
    let mut release = tokio::task::spawn_blocking(move || {
        drop(lane);
        #[cfg(all(test, unix))]
        if let Some(released) = released {
            let _ = released.send(std::thread::current().id());
        }
    });
    match tokio::time::timeout(wait, &mut release).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, ?wait, "standalone transfer release failed; chan exits without waiting for remaining transfers; their destinations may be incomplete");
        }
        Err(_) => {
            tracing::warn!(?wait, "the standalone transfer lane's release did not finish within its bound; chan exits without waiting; a transfer still running may leave its destination incomplete");
        }
    }
}

const STANDALONE_LANE_RELEASE_BOUND: Duration = Duration::from_secs(2);

/// The workspace tenant's router with no extension, as a test builds it.
#[cfg(test)]
fn router(state: Arc<AppState>) -> Router {
    router_with_extensions(state, extensions::empty_catalog())
}

/// The workspace tenant's router as a test builds it
/// ([`path_gate::host::tenant_router`] is what a tenant serves).
#[cfg(test)]
fn router_with_extensions(
    state: Arc<AppState>,
    extension_catalog: Arc<extensions::ExtensionCatalog>,
) -> Router {
    path_gate::host::test_workspace_router(&state, extension_catalog)
}

#[cfg(test)]
mod bulk_transfer_construction_tests {
    use super::*;
    use crate::bulk_transfer::{BulkTransferLane, ACTIVE_CAPACITY, WAITING_CAPACITY};
    use chan_workspace::Library;

    /// A launcher host ends its route layer's lane with itself. The launcher
    /// router installed as the host's root fallback holds the host; while the
    /// host kept that fallback for its own lifetime it owned itself, its
    /// route layer was never dropped, and the lane's two workers ran until
    /// the process exited. Dropping a lane joins its workers, so a lane that
    /// is gone has none left.
    #[tokio::test]
    async fn a_launcher_host_dropped_with_its_router_ends_its_lane() {
        let dir = tempfile::tempdir().expect("config dir");
        let library = Library::open_at(dir.path().join("config.toml")).expect("library");
        let lane = BulkTransferLane::new();
        let ended = Arc::downgrade(&lane);
        let host = Arc::new(WorkspaceHost::new(
            library,
            Arc::new(RouteLayer {
                extension_catalog: extensions::empty_catalog(),
                bulk_transfer: lane,
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
                config_watch: config_watch::ConfigWatch::new(),
            }),
        ));
        install_launcher_root_fallback(&host, None, None);
        let app = Arc::clone(&host).router();
        assert!(
            ended.upgrade().is_some(),
            "the lane lives while its host serves"
        );

        drop(app);
        drop(host);
        assert!(
            ended.upgrade().is_none(),
            "the host's route layer and its lane outlived the host's last handle and router"
        );
    }

    /// A hosted process holds one `RouteLayer`, and both tenant constructors
    /// mint from its single `bulk_transfer` field. If that field were
    /// allocated per tenant instead, a second mounted workspace would double
    /// the machine's concurrent transfer load, which is the failure the
    /// process-wide bound exists to prevent.
    #[test]
    fn one_route_layer_holds_one_lane_for_every_tenant_it_mounts() {
        let layer = RouteLayer {
            extension_catalog: extensions::empty_catalog(),
            bulk_transfer: BulkTransferLane::new(),
            client_sessions: chan_library::client_sessions::ClientSessions::new(),
            config_watch: config_watch::ConfigWatch::new(),
        };
        // Stand in for the two tenants a hosted process mounts; both come
        // from the same field the real constructors read.
        let workspace_tenant = layer.bulk_transfer.tenant();
        let terminal_tenant = layer.bulk_transfer.tenant();

        // Fill the whole process budget from one tenant, holding every job so
        // nothing drains, then prove the sibling tenant is refused.
        let mut releases = Vec::new();
        let mut held = Vec::new();
        for _ in 0..(ACTIVE_CAPACITY + WAITING_CAPACITY) {
            let (release, park) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            held.push(
                workspace_tenant
                    .submit(move |_| {
                        let _ = park.recv();
                    })
                    .expect("within the process budget"),
            );
        }

        assert!(
            terminal_tenant.submit(|_| ()).is_err(),
            "a second tenant of the same process must not get its own budget"
        );

        drop(releases);
    }
}

#[cfg(test)]
mod tenant_builder_tests {
    use super::*;
    use crate::auth::load_or_create_token;
    use crate::control_socket::{transport, ControlResponse};
    use crate::route_authority::{
        test_support::mounted_routes, Verb, FALLBACK, TERMINAL_TENANT, WORKSPACE_TENANT,
    };
    use axum::http::StatusCode;
    use chan_workspace::Library;
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use tower::ServiceExt;

    /// One line-framed control request and its reply over a built tenant's
    /// own socket. chan-server links chan-shell without its client feature,
    /// so the frame is written by hand, as in the control socket tests.
    async fn control_round_trip(socket: &std::path::Path, request: &str) -> ControlResponse {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        tokio::time::timeout(Duration::from_secs(10), async {
            let client = transport::connect(socket)
                .await
                .expect("connect control socket");
            let (read, mut write) = client.into_split();
            write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .expect("write control request");
            let mut line = String::new();
            BufReader::new(read)
                .read_line(&mut line)
                .await
                .expect("read control reply");
            serde_json::from_str(&line).expect("control response json")
        })
        .await
        .expect("control round trip timed out")
    }

    /// The test fixture's state and its tenant hold one cell, one gate, one
    /// registry of each editor, one registry of provisional folders, one
    /// reopen flag and one scope.
    #[tokio::test]
    async fn a_test_state_shares_every_part_with_its_tenant() {
        let config = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        let state = crate::state::test_support::workspace_app_state(
            library,
            root.path().to_path_buf(),
            workspace,
        );
        assert_eq!(
            state.workspace.test_shares(&state),
            [true; 7],
            "cell, gate, documents, drawings, provisional folders, reopen flag, scope"
        );
    }

    /// A tenant as the builder makes it holds the very parts its state
    /// holds, as the test fixture's does. It is built under a host, so its
    /// scope names one: two scopes with no host would pass for one.
    #[tokio::test]
    async fn a_built_tenant_shares_every_part_with_its_state() {
        let home = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let host: Arc<dyn chan_library::HostControl> =
            Arc::new(WorkspaceHost::new(library.clone(), route_builder()));
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/tenant-shares".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: Some(home.path().to_path_buf()),
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Host(Arc::downgrade(&host)),
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        let shares = artifacts.state.workspace.test_shares(&artifacts.state);
        artifacts.tasks.shutdown().await;
        assert_eq!(
            shares, [true; 7],
            "cell, gate, documents, drawings, provisional folders, reopen flag, scope"
        );
    }

    #[tokio::test]
    async fn tenant_builders_preserve_routes_and_state() {
        const CHILD: &str = "CHAN_TEST_TENANT_BUILDERS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let caller = std::thread::current()
                .name()
                .expect("libtest caller name")
                .to_owned();
            // Config and shell discovery use process-wide caches and paths.
            let home = tempfile::tempdir().unwrap();
            let output = tokio::time::timeout(
                Duration::from_secs(60),
                tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "tenant_builder_tests::tenant_builders_preserve_routes_and_state",
                        "--nocapture",
                        "--test-threads=2",
                        "--color=never",
                    ])
                    .env(CHILD, "1")
                    .env("CHAN_HOME", home.path())
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .expect("tenant builder child timed out")
            .unwrap();
            assert!(
                output.status.success(),
                "tenant builder child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("test result: ok. 1 passed;"),
                "tenant builder child did not run one test:\n{stdout}"
            );
            let passed = format!("test {caller} ... ok");
            assert!(
                stdout.lines().any(|line| line == passed),
                "tenant builder child did not run its caller: {caller}\n{stdout}"
            );
            // The child's markers say which fallback arm ran; surface them.
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            return;
        }

        let home = PathBuf::from(std::env::var_os("CHAN_HOME").unwrap());
        let root = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.join("library.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        let workspace_root = workspace.root().to_path_buf();
        let persisted_token = load_or_create_token(workspace.paths()).unwrap();
        let config = ServeConfig {
            addr: ([127, 0, 0, 1], 0).into(),
            prefix: "/builder-proof".into(),
            no_token: false,
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut workspace_app = build_app(
            library.clone(),
            workspace,
            &config,
            DesktopBridge::default(),
            chan_library::UnserveMode::Standalone,
            None,
        )
        .await
        .unwrap();
        let mut terminal_app = build_tenant_app(
            TenantBuild {
                library: library.clone(),
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: None,
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Standalone,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .unwrap();
        // The durable terminal: the one kind that carries a session store and
        // the Files surface.
        let session_dir = tempfile::tempdir().unwrap();
        let mut files_app = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: Some(session_dir.path().to_path_buf()),
                    drafts_store_root: None,
                    cwd: None,
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Standalone,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .unwrap();
        // Every built tenant serves at once: its path gate opened once its
        // records were loaded.
        for state in [&workspace_app.state, &terminal_app.state, &files_app.state] {
            let probe = async { state.gate.try_admit(crate::path_gate::Op::Read, "a.md") };
            assert!(
                crate::path_gate::top_level(probe).await.is_some(),
                "a built tenant's path gate is open"
            );
        }

        for (artifacts, inner, table) in [
            (
                &workspace_app,
                router(workspace_app.state.clone()),
                WORKSPACE_TENANT,
            ),
            (
                &terminal_app,
                terminal_router(terminal_app.state.clone()),
                TERMINAL_TENANT,
            ),
            (
                &files_app,
                terminal_router(files_app.state.clone()),
                TERMINAL_TENANT,
            ),
        ] {
            let expected: BTreeSet<_> = table
                .iter()
                .map(|(verb, path, ..)| (*verb, format!("{}{path}", config.prefix)))
                .collect();
            // The Debug walker sees nested method routes but not the nested
            // fallback. Include that row by walking the tenant's inner router.
            let inner_routes: BTreeSet<_> = mounted_routes(&inner)
                .into_iter()
                .map(|(verb, path)| (verb, format!("{}{path}", config.prefix)))
                .collect();
            assert_eq!(inner_routes, expected);
            let mut nested_expected = expected;
            assert!(nested_expected.remove(&(Verb::Any, format!("{}{FALLBACK}", config.prefix))));
            assert_eq!(mounted_routes(&artifacts.app), nested_expected);
            assert!(artifacts.control_socket.is_some());
            assert!(artifacts.state.token.is_some());
            assert_eq!(artifacts.state.token, artifacts.token);
            // The nested walk drops the fallback row, so ask the built app for
            // a client route: `serve_static` answers with the prefixed shell,
            // or with its refusal on a checkout without a bundle, where axum's
            // own fallback would answer an empty 404.
            let response = artifacts
                .app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("{}/client/route", config.prefix))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            match status {
                StatusCode::OK => {
                    eprintln!("fallback shell exercised");
                    let meta = format!("<meta name=\"chan-prefix\" content=\"{}\">", config.prefix);
                    assert!(body.contains(&meta), "fallback served no {meta}: {body}");
                }
                StatusCode::NOT_FOUND => {
                    eprintln!("fallback shell not exercised: frontend bundle unavailable");
                    assert_eq!(
                        body,
                        "frontend bundle not built; run `cd web && npm install && npm run build`"
                    );
                }
                other => panic!("fallback answered {other}: {body}"),
            }
        }
        // Client sessions are available on every tenant, including terminals
        // with and without Files. Leadership still needs a workspace.
        let socket = |artifacts: &AppArtifacts| {
            artifacts
                .control_socket
                .as_ref()
                .unwrap()
                .socket_path()
                .to_path_buf()
        };
        match control_round_trip(&socket(&workspace_app), "{\"type\":\"session_list\"}").await {
            ControlResponse::Ok { message } => assert_eq!(message, "[]"),
            other => panic!("workspace tenant did not serve the session list: {other:?}"),
        }
        for terminal in [&terminal_app, &files_app] {
            match control_round_trip(&socket(terminal), "{\"type\":\"session_list\"}").await {
                ControlResponse::Ok { message } => assert_eq!(message, "[]"),
                other => panic!("terminal tenant did not serve the session list: {other:?}"),
            }
            match control_round_trip(
                &socket(terminal),
                "{\"type\":\"session_takeover\",\"window_id\":\"w\"}",
            )
            .await
            {
                ControlResponse::Error { message } => assert_eq!(
                    message,
                    "cs session takeover is only available in a workspace window; this is a \
                     standalone terminal. Standalone terminals have no shared session to lead."
                ),
                other => panic!("terminal tenant did not refuse leadership: {other:?}"),
            }
        }
        // The unserve scope decides what a close landing on this socket does,
        // and only a built tenant shows the choice. A close for a path nothing
        // here serves is refused before any teardown: a standalone workspace
        // names the root it serves instead of firing its shutdown signal, and
        // a standalone terminal has no teardown at all.
        let unserved = session_dir.path().to_path_buf();
        let close = serde_json::json!({ "type": "close", "path": unserved }).to_string();
        match control_round_trip(&socket(&workspace_app), &close).await {
            ControlResponse::Error { message } => assert_eq!(
                message,
                format!(
                    "this server does not serve {} (it serves {})",
                    unserved.display(),
                    workspace_root.display()
                )
            ),
            other => panic!("workspace tenant did not scope the close to its root: {other:?}"),
        }
        for terminal in [&terminal_app, &files_app] {
            match control_round_trip(&socket(terminal), &close).await {
                ControlResponse::Error { message } => assert_eq!(
                    message,
                    format!(
                        "cannot unserve {} from here: this process exposes no control-socket \
                         teardown",
                        unserved.display()
                    )
                ),
                other => panic!("terminal tenant did not refuse the close: {other:?}"),
            }
        }
        // The Files surface handed to the control socket is what lets `cs open
        // PATH` run on a terminal. Without it the request is refused with the
        // `chan serve` guidance before any window is looked at; with it, as on
        // a workspace, the request reaches the connected-window check, which
        // this never-connected window fails. Neither answer touches a window.
        // The Files terminal's answer follows the surface the builder built,
        // so a surface missing on a host that supports one is caught by the
        // state assertion below, which names it, not by this probe.
        let opened = workspace_root.join("builder-proof.md");
        let open = serde_json::json!({
            "type": "open_path",
            "window_id": "builder-proof",
            "path": opened,
        })
        .to_string();
        let not_connected = String::from("window \"builder-proof\" is not connected");
        let guidance = format!(
            "cs open is only available in a workspace window; this is a standalone terminal. \
             Run 'chan serve {}' to load it as a workspace window.",
            opened.display()
        );
        let files_answer = if files_app.state.standalone_files.is_some() {
            &not_connected
        } else {
            &guidance
        };
        for (kind, artifacts, expected) in [
            ("workspace", &workspace_app, &not_connected),
            ("terminal", &terminal_app, &guidance),
            ("files terminal", &files_app, files_answer),
        ] {
            match control_round_trip(&socket(artifacts), &open).await {
                ControlResponse::Error { message } => {
                    assert_eq!(&message, expected, "{kind}: open_path refusal")
                }
                other => panic!("{kind}: open_path probe was not refused: {other:?}"),
            }
        }
        // A create over the socket is admitted through the tenant state,
        // which only the built tenant hands its socket.
        {
            let state = &workspace_app.state;
            let _window = state
                .session_registry
                .join("builder-open", true, None)
                .guard;
            let _frames = state.events_tx.subscribe();
            let create = serde_json::json!({
                "type": "open_path",
                "window_id": "builder-open",
                "path": opened,
            })
            .to_string();
            assert!(!opened.exists());
            match control_round_trip(&socket(&workspace_app), &create).await {
                ControlResponse::Ok { message } => {
                    assert_eq!(message, "open request queued for builder-proof.md")
                }
                other => panic!("workspace: open_path did not create: {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&opened).unwrap(), "");
            std::fs::remove_file(&opened).unwrap();
        }
        assert!(workspace_app.mcp_bridge.is_some());
        assert!(terminal_app.mcp_bridge.is_none());
        assert!(files_app.mcp_bridge.is_none());
        assert_eq!(workspace_app.state.workspace_root, workspace_root);
        assert_eq!(workspace_app.state.token.as_ref(), Some(&persisted_token));
        assert_eq!(
            terminal_app.state.workspace_root,
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
        );
        assert_ne!(terminal_app.state.token, workspace_app.state.token);
        assert!(workspace_app
            .state
            .workspace_cell
            .try_read()
            .unwrap()
            .is_some());
        assert!(terminal_app
            .state
            .workspace_cell
            .try_read()
            .unwrap()
            .is_none());
        assert!(files_app.state.workspace_cell.try_read().unwrap().is_none());
        // Only the durable terminal carries its session store and the Files
        // surface, and the surface follows the platform gate the builder
        // applies.
        assert!(workspace_app.state.terminal_session_dir.is_none());
        assert!(workspace_app.state.standalone_files.is_none());
        assert!(terminal_app.state.terminal_session_dir.is_none());
        assert!(terminal_app.state.standalone_files.is_none());
        assert_eq!(
            files_app.state.terminal_session_dir.as_deref(),
            Some(session_dir.path())
        );
        assert_eq!(
            files_app.state.standalone_files.is_some(),
            standalone_files_supported(),
            "the Files surface follows the platform gate: a supported host builds it"
        );
        // The blob reaper is what makes an explicit window discard drop a
        // durable terminal's saved layout, and only the built tenant wires it
        // to its session directory. A layout stored under the window id in
        // both namespaces survives the kinds that install no reaper and is
        // gone once the durable terminal's registry reaps that id. The reap
        // runs the hook inline, so there is nothing to wait for.
        let blob_dir = session_dir.path();
        let files_blob_dir = terminal_blob::files_dir(blob_dir);
        terminal_blob::put(blob_dir, "builder-proof", b"{}").unwrap();
        terminal_blob::put(&files_blob_dir, "builder-proof", b"{}").unwrap();
        workspace_app
            .state
            .terminal_sessions
            .reap_window_layout("builder-proof");
        terminal_app
            .state
            .terminal_sessions
            .reap_window_layout("builder-proof");
        assert!(terminal_blob::get(blob_dir, "builder-proof")
            .unwrap()
            .is_some());
        assert!(terminal_blob::get(&files_blob_dir, "builder-proof")
            .unwrap()
            .is_some());
        files_app
            .state
            .terminal_sessions
            .reap_window_layout("builder-proof");
        assert_eq!(terminal_blob::get(blob_dir, "builder-proof").unwrap(), None);
        assert_eq!(
            terminal_blob::get(&files_blob_dir, "builder-proof").unwrap(),
            None
        );
        // Every owned task is joined on shutdown, so a flusher or reconciler
        // that falls out of the owner's list outlives its tenant.
        assert_eq!(workspace_app.tasks.task_count(), 9);
        assert_eq!(terminal_app.tasks.task_count(), 5);
        assert_eq!(files_app.tasks.task_count(), 5);
        workspace_app.tasks.shutdown().await;
        terminal_app.tasks.shutdown().await;
        files_app.tasks.shutdown().await;
    }
}

#[cfg(test)]
mod terminal_router_tests {
    use super::*;
    use crate::terminal_sessions::{
        AttachHandle, CloseReason, CreateOptions, RestartOverrides, SessionEvent,
    };
    use chan_workspace::Library;
    use portable_pty::PtySize;
    use std::path::PathBuf;

    const HOSTED_ENGINE_CHILD: &str = "CHAN_TEST_HOSTED_TERMINAL_ENGINE_CHILD";
    const HOSTED_ENGINE_TEST: &str =
        "terminal_router_tests::a_hosted_terminal_spawns_ghostty_over_a_stored_false";

    fn terminal_create_options(command: Option<&str>) -> CreateOptions {
        CreateOptions {
            size: PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            tab_name: None,
            tab_group: None,
            window_id: None,
            mcp_env: false,
            cwd: None,
            command: command.map(str::to_owned),
            env: Default::default(),
            profile: None,
        }
    }

    async fn collect_terminal_output(
        handle: &mut AttachHandle,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let deadline = Instant::now() + timeout;
        let mut out = String::new();
        while !out.contains(needle) && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, handle.rx.recv()).await {
                Ok(Ok(SessionEvent::Output(data))) => {
                    out.push_str(&String::from_utf8_lossy(&data));
                }
                Ok(Ok(SessionEvent::Error(message))) => {
                    out.push_str(&format!("\n__ERROR__{message}\n"));
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn terminal_tenant_cwd_is_its_registry_root() {
        // A terminal tenant mounted with a cwd roots its registry there, which
        // is where its PTYs start; without one the root is the home directory.
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/terminal-cwd".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: Some(cwd.path().to_path_buf()),
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Unsupported,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        assert_eq!(artifacts.state.workspace_root, cwd.path());
        assert_eq!(
            chan_library::terminal_tenant_root(None),
            dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
            "no cwd means the home directory"
        );
    }

    /// A terminal tenant with a token file reads its token back on every
    /// build against one chan home, as a workspace tenant does; one without a
    /// file gets a fresh token per build, and `--no-token` serves none and
    /// writes nothing.
    #[tokio::test]
    async fn terminal_tenant_token_file_persists_across_builds() {
        let home = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let token_file = home.path().join("devserver").join("terminal-token");
        let config = |no_token| ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token,
            prefix: "/terminal-token-file".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let build = |token_file: Option<PathBuf>, no_token: bool| {
            let library = library.clone();
            async move {
                let mut artifacts = build_tenant_app(
                    TenantBuild {
                        library,
                        tenant: TenantKind::Terminal {
                            session_dir: None,
                            drafts_store_root: None,
                            cwd: None,
                            token_file,
                        },
                        desktop: DesktopBridge::default(),
                        unserve: chan_library::UnserveMode::Unsupported,
                        control_identity: None,
                        bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                        client_sessions: chan_library::client_sessions::ClientSessions::new(),
                    },
                    &config(no_token),
                )
                .await
                .expect("build terminal app");
                let token = artifacts.token.clone();
                assert_eq!(artifacts.state.token, token);
                artifacts.tasks.shutdown().await;
                token
            }
        };

        assert_eq!(build(Some(token_file.clone()), true).await, None);
        assert!(!token_file.exists(), "--no-token writes no token file");

        let first = build(Some(token_file.clone()), false).await.unwrap();
        assert_eq!(std::fs::read_to_string(&token_file).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(build(Some(token_file.clone()), false).await.unwrap(), first);

        let fresh = build(None, false).await.unwrap();
        assert_ne!(fresh, first);
        assert_ne!(build(None, false).await.unwrap(), fresh);
    }

    /// Read `terminal_roster` frames off `events` until one lists `id` with
    /// `window_live` equal to `want`, panicking with the last entry for `id`
    /// when none does within ten seconds.
    async fn await_roster_liveness(
        events: &mut tokio::sync::broadcast::Receiver<String>,
        id: &str,
        want: bool,
        label: &str,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut last = None;
        loop {
            let frame = match tokio::time::timeout_at(deadline, events.recv()).await {
                Ok(Ok(frame)) => frame,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(error)) => panic!("{label}: the event bus closed: {error}"),
                Err(_) => panic!(
                    "{label}: no terminal_roster frame listed {id} with window_live={want} \
                     within 10s; {}",
                    match &last {
                        None => "no roster frame arrived".to_string(),
                        Some(entry) => format!("the last one listed it as {entry:?}"),
                    }
                ),
            };
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(&frame) else {
                continue;
            };
            if frame["type"] != "terminal_roster" {
                continue;
            }
            let entry = frame["sessions"]
                .as_array()
                .and_then(|sessions| sessions.iter().find(|entry| entry["id"] == id))
                .cloned();
            if entry
                .as_ref()
                .is_some_and(|entry| entry["window_live"] == want)
            {
                return;
            }
            last = Some(entry);
        }
    }

    /// A tenant as the builder makes it pushes the terminal roster when a
    /// session's window gains its first socket and when it loses its last one,
    /// with the session's `window_live` following, though no session changed.
    #[tokio::test]
    async fn roster_is_pushed_when_a_sessions_window_connects_or_disconnects() {
        let home = tempfile::tempdir().unwrap();
        let library = Library::open_at(home.path().join("library.toml")).unwrap();
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/terminal-roster-live".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: Some(home.path().to_path_buf()),
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Unsupported,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        let mut events = artifacts.state.events_tx.subscribe();
        let registry = artifacts.terminal_sessions.clone();
        let mut options = terminal_create_options(Some("sleep 30"));
        options.window_id = Some("w-roster-live".into());
        let session = registry
            .create(options)
            .expect("create a windowed terminal");
        let id = session.id().to_owned();

        await_roster_liveness(&mut events, &id, false, "after the create").await;
        let page = artifacts
            .state
            .window_presence
            .connect("w-roster-live", None);
        await_roster_liveness(&mut events, &id, true, "after its window connected").await;
        drop(page);
        await_roster_liveness(&mut events, &id, false, "after its window disconnected").await;

        drop(session);
        registry.close(&id, CloseReason::Explicit);
        artifacts.tasks.shutdown().await;
    }

    async fn run_hosted_engine_child() {
        // Match the repository-wide real-PTY/FS timing gate used by the route
        // and workspace tests. This child is its own process, so an in-process
        // mutex would not keep the shell probe out of their critical sections.
        let gate = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(std::env::temp_dir().join("chan-fs-timing-test.gate"))
            .expect("open PTY timing gate");
        gate.lock().expect("acquire PTY timing gate");

        let chan_home = std::env::var_os("CHAN_HOME").expect("isolated CHAN_HOME");
        let chan_home = std::path::PathBuf::from(chan_home);
        assert_eq!(
            crate::config::default_path(),
            chan_home.join("server.toml"),
            "the hosted engine test must use its isolated config store"
        );
        // What an install that chose xterm.js holds; the tenant loads the file
        // at startup and again at each spawn for the declared profiles.
        std::fs::write(
            crate::config::default_path(),
            "[terminal]\nghostty = false\n",
        )
        .expect("store the retired engine choice");

        let library = Library::open_at(chan_home.join("library.toml")).expect("open library");
        let config = ServeConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            no_token: true,
            prefix: "/terminal-hosted-proof".into(),
            idle_timeout: None,
            open_browser: false,
            search_aggression: None,
            settings_disabled: false,
            verbose: false,
        };
        let mut artifacts = build_tenant_app(
            TenantBuild {
                library,
                tenant: TenantKind::Terminal {
                    session_dir: None,
                    drafts_store_root: None,
                    cwd: None,
                    token_file: None,
                },
                desktop: DesktopBridge::default(),
                unserve: chan_library::UnserveMode::Unsupported,
                control_identity: None,
                bulk_transfer: crate::bulk_transfer::BulkTransferLane::new(),
                client_sessions: chan_library::client_sessions::ClientSessions::new(),
            },
            &config,
        )
        .await
        .expect("build terminal app");
        let registry = artifacts.terminal_sessions.clone();
        let mut original = registry
            .create(terminal_create_options(None))
            .expect("create original hosted terminal");
        let original_id = original.id().to_owned();

        original.send_input(b"printf 'EXISTING=<%s>\\n' \"$CHAN_TERMINAL\"\n");
        let existing =
            collect_terminal_output(&mut original, "EXISTING=<ghostty>", Duration::from_secs(30))
                .await;
        assert!(
            existing.contains("EXISTING=<ghostty>"),
            "a hosted shell does not carry CHAN_TERMINAL=ghostty: {existing:?}"
        );

        let mut created = registry
            .create(terminal_create_options(Some(
                "printf 'CREATED=<%s>\\n' \"$CHAN_TERMINAL\"",
            )))
            .expect("create a second hosted terminal");
        let created_out =
            collect_terminal_output(&mut created, "CREATED=<ghostty>", Duration::from_secs(30))
                .await;
        assert!(
            created_out.contains("CREATED=<ghostty>"),
            "a hosted command does not carry CHAN_TERMINAL=ghostty: {created_out:?}"
        );

        assert!(
            registry
                .restart(&original_id, RestartOverrides::default())
                .expect("restart hosted terminal"),
            "original hosted terminal disappeared before restart"
        );
        let mut restarted = registry
            .attach(&original_id, None)
            .expect("attach restarted hosted terminal");
        restarted.send_input(b"printf 'RESTARTED=<%s>\\n' \"$CHAN_TERMINAL\"\n");
        let restarted_out = collect_terminal_output(
            &mut restarted,
            "RESTARTED=<ghostty>",
            Duration::from_secs(30),
        )
        .await;
        assert!(
            restarted_out.contains("RESTARTED=<ghostty>"),
            "a restarted hosted shell does not carry CHAN_TERMINAL=ghostty: {restarted_out:?}"
        );

        registry.close(created.id(), CloseReason::Explicit);
        registry.close(&original_id, CloseReason::Explicit);
        artifacts.tasks.shutdown().await;
    }

    #[tokio::test]
    async fn a_hosted_terminal_spawns_ghostty_over_a_stored_false() {
        if std::env::var_os(HOSTED_ENGINE_CHILD).is_some() {
            run_hosted_engine_child().await;
            return;
        }

        let caller = std::thread::current()
            .name()
            .expect("libtest caller name")
            .to_owned();

        // CHAN_HOME is process-global. Run the behavioral body in an exact-
        // filtered child test process so the real default-path load/save pair
        // is isolated without racing unrelated tests in this binary.
        let home = tempfile::tempdir().expect("isolated chan home");
        let output = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--exact")
            .arg(HOSTED_ENGINE_TEST)
            .arg("--nocapture")
            .arg("--test-threads=2")
            .arg("--color=never")
            .env(HOSTED_ENGINE_CHILD, "1")
            .env("CHAN_HOME", home.path())
            .output()
            .await
            .expect("run isolated hosted terminal test");
        assert!(
            output.status.success(),
            "isolated hosted terminal proof failed (status={}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "hosted terminal child did not run one test:\n{stdout}"
        );
        let passed = format!("test {caller} ... ok");
        assert!(
            stdout.lines().any(|line| line == passed),
            "hosted terminal child did not run its caller: {caller}\n{stdout}"
        );
    }

    // Constructing the slim terminal router asserts its routes assemble without
    // an axum conflict -- in particular the standalone-transfer pair
    // (`/api/fs/upload` POST + `/api/fs/{*path}` GET) coexisting on this
    // tenant. A conflict panics at build time, which would otherwise only
    // surface when a real standalone-terminal window opens.
    #[tokio::test]
    async fn terminal_router_assembles_with_standalone_transfer_routes() {
        let state = crate::state::test_support::make_test_state(false);
        let _router = terminal_router(state);
    }

    // The terminal tenant's transfer route re-roots its wildcard capture at
    // the filesystem root, so `/api/fs/<abs-path>` must resolve and serve
    // the absolute target. Serving real bytes through the assembled router
    // pins the capture shape the handler depends on.
    #[tokio::test]
    async fn terminal_router_serves_absolute_paths_via_wildcard_capture() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("probe.txt");
        std::fs::write(&file, b"wildcard capture probe").expect("write probe");

        let state = crate::state::test_support::make_test_state(false);
        let app = terminal_router(state);
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/fs{}?download=1", file.display()))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
        assert_eq!(&bytes[..], b"wildcard capture probe");

        // The removed `/api/files` alias answers 404 like any unknown path.
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/files{}?download=1", file.display()))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_and_terminal_routes_report_the_same_unreadable_path() {
        use axum::body::to_bytes;
        use std::os::unix::net::UnixListener;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("not-a-readable-file.sock");
        let _listener = UnixListener::bind(&socket).expect("bind socket");
        let state = crate::state::test_support::make_test_state(false);
        let apps = [router(state.clone()), terminal_router(state)];
        let mut refusals = Vec::new();
        for app in apps {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!(
                            "/api/fs{}?download=1&root=filesystem",
                            socket.display()
                        ))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            refusals.push((status, body));
        }
        assert_eq!(refusals[0], refusals[1]);
        assert_eq!(refusals[0].0, axum::http::StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&refusals[0].1).contains("cannot read"));
    }

    #[tokio::test]
    async fn workspace_and_terminal_routes_apply_the_same_directory_ceiling() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        const CAP: u64 = 4096;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("over.bin"), vec![b'x'; CAP as usize + 1]).unwrap();
        let state =
            crate::state::test_support::make_test_state_with_transfer_max_bytes(false, Some(CAP));
        let apps = [router(state.clone()), terminal_router(state)];
        let mut refusals = Vec::new();
        for app in apps {
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!(
                            "/api/fs{}?download=1&root=filesystem",
                            dir.path().display()
                        ))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            refusals.push((status, body));
        }
        assert_eq!(refusals[0], refusals[1]);
        assert_eq!(refusals[0].0, axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        assert!(String::from_utf8_lossy(&refusals[0].1).contains("6656 bytes exceeds"));
        assert!(String::from_utf8_lossy(&refusals[0].1).contains("4096"));
    }

    /// The shells endpoint must be reachable from the SLIM terminal router,
    /// not just the full workspace one. A terminal-only window is served by
    /// this router and is the likeliest place to want a profile picker, so a
    /// full-router-only mount would 404 in exactly the case that matters most.
    /// This is a route-wiring assertion, not a discovery one: the profile list
    /// is whatever the host has, and may legitimately be empty.
    #[tokio::test]
    async fn terminal_router_serves_the_shells_endpoint() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let state = crate::state::test_support::make_test_state(false);
        let app = terminal_router(state);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/terminal/shells")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::OK,
            "the slim terminal router must mount /api/terminal/shells",
        );
        let bytes = to_bytes(response.into_body(), 1 << 20).await.expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert!(
            body.get("profiles").and_then(|p| p.as_array()).is_some(),
            "shells response must carry a profiles array, got {body}",
        );
        // Present as a key even when nothing is configured, so the SPA can
        // distinguish "no default" from "field missing on an older server".
        assert!(body.get("default_profile").is_some());
    }

    fn create_request(body: String) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/fs")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))
            .unwrap()
    }

    // JSON escaping makes a create's body longer than the text it carries
    // (a newline costs 2 bytes), so a text under the write limit can arrive
    // in a body past axum's 2 MiB default. The route takes it whole.
    #[tokio::test]
    async fn terminal_create_takes_a_text_whose_escaped_body_passes_the_default_limit() {
        use tower::ServiceExt;

        let fx = crate::routes::standalone_fs::test_fixture::files_fixture();
        let text = "\n".repeat(chan_workspace::TEXT_WRITE_LIMIT as usize * 3 / 4);
        let body =
            serde_json::json!({"path": "escaped.md", "is_dir": false, "content": text}).to_string();
        assert!(
            body.len() > 2 * 1024 * 1024,
            "fixture: the body passes axum's default limit"
        );
        let response = terminal_router(fx.state.clone())
            .oneshot(create_request(body))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::CREATED);
        assert_eq!(
            std::fs::read_to_string(fx.root.join("escaped.md")).unwrap(),
            text
        );
    }

    #[tokio::test]
    async fn terminal_create_refuses_a_body_past_its_limit() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let fx = crate::routes::standalone_fs::test_fixture::files_fixture();
        let body = serde_json::json!({
            "path": "huge.md",
            "is_dir": false,
            "content": "x".repeat(FS_CREATE_BODY_LIMIT),
        })
        .to_string();
        let response = terminal_router(fx.state.clone())
            .oneshot(create_request(body))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.expect("body");
        let refusal: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(
            refusal,
            serde_json::json!({"error": "the request body is too large"})
        );
        assert!(!fx.root.join("huge.md").exists());
    }

    /// The create route's body limit, 16 MiB, written out here so the tests
    /// pin the value and not whatever the constant holds.
    const CREATE_LIMIT: usize = 16 * 1024 * 1024;

    /// A create of `path` holding `x`, padded with JSON whitespace to
    /// exactly `len` bytes, so nothing but its length can refuse it.
    fn padded_create(path: &str, len: usize) -> String {
        let head = format!(r#"{{"path":"{path}","is_dir":false,"content":"x""#);
        let body = format!("{head}{}}}", " ".repeat(len - head.len() - 1));
        assert_eq!(body.len(), len, "fixture: the body's length");
        body
    }

    #[tokio::test]
    async fn terminal_create_takes_a_body_exactly_at_its_limit() {
        use tower::ServiceExt;

        let fx = crate::routes::standalone_fs::test_fixture::files_fixture();
        let response = terminal_router(fx.state.clone())
            .oneshot(create_request(padded_create("limit.md", CREATE_LIMIT)))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::CREATED);
        assert_eq!(
            std::fs::read_to_string(fx.root.join("limit.md")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn terminal_create_refuses_a_body_one_byte_past_its_limit() {
        use axum::body::to_bytes;
        use tower::ServiceExt;

        let fx = crate::routes::standalone_fs::test_fixture::files_fixture();
        let response = terminal_router(fx.state.clone())
            .oneshot(create_request(padded_create("limit.md", CREATE_LIMIT + 1)))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
        let bytes = to_bytes(response.into_body(), 1 << 16).await.expect("body");
        let refusal: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(
            refusal,
            serde_json::json!({"error": "the request body is too large"})
        );
        assert!(!fx.root.join("limit.md").exists());
    }
}

#[cfg(test)]
mod wildcard_capture_tests {
    use super::*;

    // api_headings and api_backlinks feed their wildcard capture verbatim
    // into graph lookups keyed by workspace-relative paths WITHOUT a leading
    // slash; a capture that included the slash would silently return empty
    // results instead of erroring. This reflector pins axum's side of that
    // contract: the catch-all capture excludes the slash separating it from
    // the route prefix.
    #[tokio::test]
    async fn wildcard_capture_excludes_the_leading_slash() {
        use tower::ServiceExt;

        let app: Router = Router::new().route(
            "/api/headings/{*path}",
            axum::routing::get(
                |axum::extract::Path(path): axum::extract::Path<String>| async move { path },
            ),
        );
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/headings/notes/a.md")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body");
        assert_eq!(&bytes[..], b"notes/a.md");
    }
}

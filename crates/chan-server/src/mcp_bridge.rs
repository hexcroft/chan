//! In-process MCP server exposed over a local IPC transport.
//!
//! External agents connect through `chan __mcp-proxy`, which pipes stdio
//! through the bridge endpoint. A session reads no request until the tenant
//! has loaded the recovery records a previous process left and sent its
//! server factory ([`McpServerFactory`]), so no tool touches the workspace
//! while a path whose text its file lacks could still read as free. Each
//! session serves a server of its own, built from that factory. `read_file`
//! and `write_file` answer through the factory's hosted text adapter
//! ([`crate::path_gate::hosted_text`]), never through its workspace
//! resolver: the adapter takes the cell without waiting for it, so a reset
//! or an import that holds the cell answers them busy. The other tools
//! borrow the tenant's workspace through the factory's resolver. Each reads
//! the cell as it runs, waiting in async code for any reset or import to
//! install its replacement, and only then takes a thread of the blocking
//! pool for its body: no thread of the pool waits for the cell. Requests
//! waiting for the cell, idle sessions and stalled response writes do not
//! retain the workspace; a request queued for a thread of the pool holds the
//! workspace it resolved, as a running body does; a cleared cell answers
//! "workspace is closed".
//!
//! Transport: the bridge reuses the control socket's cross-platform
//! [`transport`](crate::control_socket::transport) module -- a Unix-domain
//! socket on unix, a named pipe on Windows -- so MCP is reachable on both.
//! `chan_llm::mcp::Server::serve_io` is generic over `AsyncRead + AsyncWrite`,
//! so the platform-specific stream halves plug straight in with no chan-llm
//! change.
//!
//! Lifetime: `build_app` starts the bridge and keeps its `BridgeHandle` in
//! the tenant keepalive. Unmount gives tenant tasks up to five seconds of
//! shutdown grace, then drops the keepalive, aborting the accept loop and its
//! owned sessions before the host waits for workspace release. Dropping a
//! session cancels its requests. A peer transport close without a cancel
//! notification first gives rmcp up to five seconds to drain responses.
//! JSON tool bodies stop at their next walked entry, report file or search
//! seed after their flag is set; dropping the request future also sets it.
//! A seed includes all its hops. Work between checks, individual blocking
//! calls and lock waits can retain the workspace; chan-llm's design document
//! describes those cancellation boundaries.

use std::path::{Path, PathBuf};

use rand::RngCore;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::control_socket::transport;
use crate::path_gate::host::McpServerFactory;

/// Pick a unique IPC endpoint path in a validated Unix runtime directory or `/tmp/chan-control-<uid>`, or a named pipe on Windows.
pub fn pick_socket_path() -> PathBuf {
    pick_named_socket_path("mcp")
}

fn random_suffix() -> String {
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// macOS caps `sun_path` at 104 bytes, so the suffix and the fixed private `/tmp/chan-control-<uid>` fallback keep the full path short. On Windows a named pipe is `\\.\pipe\chan-<name>-<pid>-<8 hex>`.
#[cfg(unix)]
pub(crate) fn pick_named_socket_path(name: &str) -> PathBuf {
    unix_socket_dir().join(format!(
        "chan-{name}-{}-{}.sock",
        std::process::id(),
        random_suffix()
    ))
}

/// The runtime directory chan-shell resolves for this process (its override,
/// else `$XDG_RUNTIME_DIR` as given), which the desktop handoff endpoint and
/// devserver discovery place their sockets from.
#[cfg(unix)]
pub(crate) fn runtime_dir() -> Option<PathBuf> {
    isolate_tests();
    chan_shell::runtime_dir()
}

/// Where this process binds its control and MCP sockets: chan-shell's control
/// socket directory. A rejected directory is logged; the bind refuses an
/// unsafe fallback with its own diagnostic.
#[cfg(unix)]
pub(crate) fn unix_socket_dir() -> PathBuf {
    isolate_tests();
    chan_shell::control_socket_dir(|err| tracing::warn!("local socket directory rejected: {err}"))
}

/// chan-server's own tests place and search every local endpoint in a private
/// directory of their process, so a test server never binds beside, and a
/// test client never probes, the developer's running chan. The directory is
/// made on first use, so a re-run test child that set its own override first
/// keeps that one.
#[cfg(unix)]
fn isolate_tests() {
    #[cfg(test)]
    chan_shell::isolate_runtime_dir_for_tests();
}

#[cfg(windows)]
pub(crate) fn pick_named_socket_path(name: &str) -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\chan-{name}-{}-{}",
        std::process::id(),
        random_suffix()
    ))
}

/// Connect stdio to a running chan-server MCP endpoint. Used by the
/// `chan __mcp-proxy` and `chan-desktop __mcp-proxy` hidden commands.
pub async fn run_stdio_proxy(socket: PathBuf) -> std::io::Result<()> {
    use tokio::io::{stdin, stdout};

    let client = connect_mcp(&socket).await?;
    let (mut read_sock, mut write_sock) = client.into_split();
    let mut stdin = stdin();
    let mut stdout = stdout();
    let to_socket = tokio::io::copy(&mut stdin, &mut write_sock);
    let from_socket = tokio::io::copy(&mut read_sock, &mut stdout);
    tokio::select! {
        r = to_socket => {
            r?;
        }
        r = from_socket => {
            r?;
        }
    }
    Ok(())
}

/// Connect to the MCP endpoint. On unix a stale configured socket falls back
/// to a live `chan-mcp-*.sock` sibling (a server that re-minted its path);
/// named pipes are not filesystem nodes, so Windows just connects.
#[cfg(unix)]
async fn connect_mcp(socket: &Path) -> std::io::Result<transport::Client> {
    connect_mcp_in(socket, mcp_socket_fallback_dirs(socket)).await
}

#[cfg(not(unix))]
async fn connect_mcp(socket: &Path) -> std::io::Result<transport::Client> {
    transport::connect(socket).await
}

#[cfg(unix)]
async fn connect_mcp_in<I, P>(socket: &Path, fallback_dirs: I) -> std::io::Result<transport::Client>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    match connect_owner_socket(socket).await {
        Ok(client) => Ok(client),
        Err(primary) if should_try_mcp_socket_fallback(&primary) => {
            for candidate in mcp_socket_fallback_candidates_in(fallback_dirs, socket) {
                if let Ok(client) = connect_owner_socket(&candidate).await {
                    tracing::warn!(
                        configured = %socket.display(),
                        fallback = %candidate.display(),
                        "configured MCP socket is stale; using live fallback"
                    );
                    return Ok(client);
                }
            }
            Err(primary)
        }
        Err(primary) => Err(primary),
    }
}

#[cfg(unix)]
async fn connect_owner_socket(socket: &Path) -> std::io::Result<transport::Client> {
    let dir = socket
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("MCP socket {} has no directory", socket.display()),
            )
        })?;
    chan_shell::validate_control_socket_dir(dir)?;
    crate::local_socket::owner_socket_metadata(socket, crate::local_socket::effective_uid())?;
    transport::connect(socket).await
}

/// Every directory a server may have bound its MCP socket in: the configured
/// socket's own, then the directories chan-shell searches for servers of this
/// process's environment (the override; else a valid runtime directory alone;
/// else the private fallback when it exists and validates). Nothing is
/// created; the candidate search validates each directory again.
#[cfg(unix)]
fn mcp_socket_fallback_dirs(socket: &Path) -> Vec<PathBuf> {
    isolate_tests();
    socket_dir_then(
        socket,
        chan_shell::control_socket_search_dirs(report_search_dir),
    )
}

/// [`mcp_socket_fallback_dirs`] without the override, for a given
/// `$XDG_RUNTIME_DIR` and fallback parent.
#[cfg(all(test, unix))]
fn mcp_socket_fallback_dirs_from(
    socket: &Path,
    xdg: Option<&Path>,
    fallback_root: &Path,
) -> Vec<PathBuf> {
    socket_dir_then(
        socket,
        chan_shell::control_socket_search_dirs_at(xdg, fallback_root, report_search_dir),
    )
}

#[cfg(unix)]
fn socket_dir_then(socket: &Path, search: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(parent) = socket.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        push_unique_path(&mut dirs, parent.to_path_buf());
    }
    for dir in search {
        push_unique_path(&mut dirs, dir);
    }
    dirs
}

/// The proxy's stdout carries the MCP stream, so a rejected search directory
/// goes to the log alone.
#[cfg(unix)]
fn report_search_dir(err: &std::io::Error) {
    tracing::warn!("MCP socket search directory rejected: {err}");
}

#[cfg(unix)]
fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

#[cfg(unix)]
fn should_try_mcp_socket_fallback(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(unix)]
fn mcp_socket_fallback_candidates_in<I, P>(dirs: I, preferred: &Path) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    mcp_socket_fallback_candidates_for_uid(dirs, preferred, crate::local_socket::effective_uid())
}

#[cfg(unix)]
fn mcp_socket_fallback_candidates_for_uid<I, P>(
    dirs: I,
    preferred: &Path,
    euid: u32,
) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut out = Vec::new();
    let mut seen_dirs = Vec::new();
    for dir in dirs {
        let dir = dir.as_ref();
        if seen_dirs.iter().any(|seen| seen == dir) {
            continue;
        }
        seen_dirs.push(dir.to_path_buf());
        if chan_shell::validate_control_socket_dir(dir).is_err() {
            continue;
        }
        let read_dir = match std::fs::read_dir(dir) {
            Ok(read_dir) => read_dir,
            Err(_) => continue,
        };
        let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = read_dir
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let path = entry.path();
                if path == preferred {
                    return None;
                }
                let name = path.file_name()?.to_str()?;
                if !name.starts_with("chan-mcp-") || !name.ends_with(".sock") {
                    return None;
                }
                let metadata = crate::local_socket::owner_socket_metadata(&path, euid).ok()?;
                let modified = metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                Some((modified, path))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        out.extend(candidates.into_iter().map(|(_, path)| path));
    }
    out
}

/// Bridge handle returned from `start`. Drop = abort the accept loop and sessions
/// and (on unix) unlink the socket file; a Windows named pipe is reclaimed
/// by the OS once the last handle drops. The tenant keepalive owns this handle
/// and drops it during unmount, before the workspace-release wait.
pub struct BridgeHandle {
    socket_path: PathBuf,
    accept_loop: Option<JoinHandle<()>>,
    #[cfg(all(test, unix))]
    accepted: std::sync::Arc<tokio::sync::Semaphore>,
}

impl BridgeHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        if let Some(h) = self.accept_loop.take() {
            h.abort();
        }
        // Unix sockets are filesystem nodes that must be unlinked; a Windows
        // named pipe has no path node and is reclaimed by the OS.
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
        #[cfg(test)]
        readiness::forget(&self.socket_path);
    }
}

/// Bind the endpoint and spawn an accept loop. Each accepted connection is
/// a session of its own at once, so the loop never waits for the tenant and
/// a Windows pipe instance is renewed at each accept. A session reads
/// nothing of its connection until `ready` holds the tenant's server
/// factory ([`ready_server`]), then serves the hosted
/// `chan_llm::mcp::Server` it built from it: `read_file` and `write_file`
/// through the factory's hosted text adapter, and the other tools through
/// its workspace resolver. Only a running tool invokes the resolver, so
/// session admission does not wait on a workspace swap or retain a
/// workspace snapshot.
pub fn start(
    socket_path: PathBuf,
    ready: watch::Receiver<Option<McpServerFactory>>,
) -> std::io::Result<BridgeHandle> {
    #[cfg(unix)]
    {
        let dir = socket_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("MCP socket {} has no directory", socket_path.display()),
                )
            })?;
        chan_shell::validate_control_socket_dir(dir)?;
    }
    let mut listener = transport::bind(&socket_path)?;
    #[cfg(all(test, unix))]
    let accepted = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    #[cfg(all(test, unix))]
    let acceptance = accepted.clone();
    #[cfg(test)]
    let record = readiness::record(&socket_path);

    let accept_loop = tokio::spawn(async move {
        let mut sessions = JoinSet::new();
        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => accepted,
                _ = sessions.join_next(), if !sessions.is_empty() => continue,
            };
            let conn = match accepted {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::warn!("mcp bridge accept: {e}");
                    // Brief pause so a transient error doesn't spin
                    // a tight CPU loop; the listener stays alive.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            let ready = ready.clone();
            #[cfg(test)]
            let record = record.clone();
            sessions.spawn(async move {
                #[cfg(test)]
                let waiting = readiness::first_look(&record, ready.borrow().is_some());
                let server = ready_server(ready).await;
                #[cfg(test)]
                drop(waiting);
                let Some(server) = server else {
                    return;
                };
                let (read, write) = conn.into_split();
                if let Err(e) = server.serve_io(read, write).await {
                    tracing::debug!("mcp bridge session: {e}");
                }
            });
            #[cfg(all(test, unix))]
            acceptance.add_permits(1);
        }
    });

    Ok(BridgeHandle {
        socket_path,
        accept_loop: Some(accept_loop),
        #[cfg(all(test, unix))]
        accepted,
    })
}

/// A session's server, built from the tenant's factory as `ready` holds it:
/// the value it holds now where that is a factory, whether or not its
/// sender is still there, else the factory it holds when the session first
/// wakes to find one, the latest sent by then. The tenant sends one
/// factory, once the recovery records a previous process left are loaded,
/// so no session reads a request of any tool before then. `None` where the
/// sender dropped while it held none: the session ends with nothing read.
async fn ready_server(
    mut ready: watch::Receiver<Option<McpServerFactory>>,
) -> Option<chan_llm::mcp::Server> {
    let factory = ready.wait_for(Option::is_some).await.ok()?;
    factory.as_ref().map(McpServerFactory::build)
}

/// What a test reads of a bridge's sessions, keyed by the bridge's socket
/// path: how each accepted session first found `ready`, and how many wait
/// for it now. A tenant's start binds its bridge out of a test's reach, so
/// the record is found by that path, which a hold of the tenant's recovery
/// load hands the test.
#[cfg(test)]
pub(crate) mod readiness {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};

    use tokio::sync::{oneshot, watch};

    use crate::state::AppState;

    /// How an accepted session found `ready` at its first look.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum FirstLook {
        /// It held no factory: the session waited.
        Waited,
        /// It held the factory: the session served at once.
        Immediate,
    }

    /// A bridge's sessions as a test reads them.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Sessions {
        /// Each accepted session's first look, in the order they looked.
        pub(crate) first_looks: Vec<FirstLook>,
        /// How many sessions wait for `ready` now.
        pub(crate) waiting: usize,
    }

    static BRIDGES: LazyLock<Mutex<HashMap<PathBuf, watch::Sender<Sessions>>>> =
        LazyLock::new(Default::default);

    /// The record of the bridge bound at `socket`, made where there is none.
    pub(super) fn record(socket: &Path) -> watch::Sender<Sessions> {
        BRIDGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(socket.to_path_buf())
            .or_insert_with(|| watch::Sender::new(Sessions::default()))
            .clone()
    }

    pub(super) fn forget(socket: &Path) {
        BRIDGES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(socket);
    }

    /// The sessions of the bridge bound at `socket`, as they change.
    pub(crate) fn sessions(socket: &Path) -> watch::Receiver<Sessions> {
        record(socket).subscribe()
    }

    /// A session's wait for `ready`, counted until it drops.
    pub(super) struct Waiting(watch::Sender<Sessions>);

    impl Drop for Waiting {
        fn drop(&mut self) {
            self.0.send_modify(|sessions| sessions.waiting -= 1);
        }
    }

    /// Note a session's first look at `ready`, which found the factory
    /// where `found` is true. A session that waits is counted as waiting
    /// until the answer drops.
    pub(super) fn first_look(record: &watch::Sender<Sessions>, found: bool) -> Option<Waiting> {
        if found {
            record.send_modify(|sessions| sessions.first_looks.push(FirstLook::Immediate));
            return None;
        }
        record.send_modify(|sessions| {
            sessions.first_looks.push(FirstLook::Waited);
            sessions.waiting += 1;
        });
        Some(Waiting(record.clone()))
    }

    /// A test's hold of the next recovery load of the tenant over a root.
    struct LoadHold {
        /// The bridge endpoint the tenant advertises, noted as it binds.
        endpoint: Option<PathBuf>,
        entered: oneshot::Sender<Option<PathBuf>>,
        release: oneshot::Receiver<()>,
    }

    static LOAD_HOLDS: LazyLock<Mutex<HashMap<PathBuf, LoadHold>>> =
        LazyLock::new(Default::default);

    /// Both ends key a root by its canonical path: a test holds a temporary
    /// directory's path, a workspace its canonical root.
    fn root_key(root: &Path) -> PathBuf {
        std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
    }

    /// Hold the next recovery load of the tenant over `root` at its start:
    /// the load sends the tenant's advertised bridge endpoint on the first
    /// answer and waits until the second is sent or dropped.
    pub(crate) fn hold_recovery_load(
        root: &Path,
    ) -> (oneshot::Receiver<Option<PathBuf>>, oneshot::Sender<()>) {
        let (entered, at_hold) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let hold = LoadHold {
            endpoint: None,
            entered,
            release: released,
        };
        LOAD_HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(root_key(root), hold);
        (at_hold, release)
    }

    /// Note the bridge endpoint the tenant over `root` advertises, for a
    /// hold of its recovery load to hand over.
    pub(crate) fn note_endpoint(root: &Path, endpoint: Option<&Path>) {
        if let Some(hold) = LOAD_HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&root_key(root))
        {
            hold.endpoint = endpoint.map(Path::to_path_buf);
        }
    }

    /// Run the hold of the recovery load of the tenant over `root`, where a
    /// test set one.
    pub(crate) async fn recovery_load(root: &Path) {
        let hold = LOAD_HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&root_key(root));
        if let Some(hold) = hold {
            let _ = hold.entered.send(hold.endpoint);
            let _ = hold.release.await;
        }
    }

    /// A test's hold of the start of the tenant over a root, before its
    /// recovery load.
    struct StartHold {
        entered: oneshot::Sender<Arc<AppState>>,
        release: oneshot::Receiver<()>,
    }

    static START_HOLDS: LazyLock<Mutex<HashMap<PathBuf, StartHold>>> =
        LazyLock::new(Default::default);

    /// Hold the next start of the tenant over `root` once its state is
    /// built, before its recovery load: the start sends its state on the
    /// first answer and waits until the second is sent or dropped.
    pub(crate) fn hold_recovery_start(
        root: &Path,
    ) -> (oneshot::Receiver<Arc<AppState>>, oneshot::Sender<()>) {
        let (entered, at_hold) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let hold = StartHold {
            entered,
            release: released,
        };
        START_HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(root_key(root), hold);
        (at_hold, release)
    }

    /// Run the hold of the start of the tenant over `root`, whose state is
    /// `state`, where a test set one.
    pub(crate) async fn recovery_start(root: &Path, state: &Arc<AppState>) {
        let hold = START_HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&root_key(root));
        if let Some(hold) = hold {
            let _ = hold.entered.send(Arc::clone(state));
            let _ = hold.release.await;
        }
    }
}

#[cfg(test)]
#[path = "mcp_bridge_tests.rs"]
mod hosted_tests;

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// The bound on a test body and on each wait in it for a release the
    /// test does not cause itself. A green run ends every such wait by the
    /// order of its events, long before this; the client that could hold
    /// the workspace stays connected throughout, so a session that keeps
    /// the workspace keeps it until this runs out, red and not hung. How
    /// long the release takes on a loaded host is not measured.
    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Wait, at most half the hang guard, for the workspace behind `weak` to
    /// be let go: no owner left and its writer lock free. How long after
    /// `from` that was, or `None` when it never was.
    async fn let_go_since(
        weak: &std::sync::Weak<chan_workspace::Workspace>,
        lock_dir: &Path,
        from: std::time::Instant,
    ) -> Option<Duration> {
        tokio::time::timeout(HANG_GUARD / 2, async {
            while weak.strong_count() != 0 || !chan_workspace::lock::is_free(lock_dir) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .ok()
        .map(|()| from.elapsed())
    }

    fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    /// `ready` as a tenant leaves it once its recovery records are loaded:
    /// holding `factory`, its sender gone, which a session reads as it is.
    fn ready_with(factory: McpServerFactory) -> watch::Receiver<Option<McpServerFactory>> {
        watch::channel(Some(factory)).1
    }

    /// A factory over `workspace_for` and the hosted text adapter of a
    /// tenant whose state is gone, which answers every call closed: a test
    /// that reads no text through the adapter still serves its sessions
    /// through one.
    fn gone_tenant<F, Resolved>(workspace_for: F) -> McpServerFactory
    where
        F: Fn() -> Resolved + Send + Sync + 'static,
        Resolved:
            std::future::Future<Output = Option<Arc<chan_workspace::Workspace>>> + Send + 'static,
    {
        McpServerFactory::test_hosted(workspace_for, std::sync::Weak::new())
    }

    #[tokio::test]
    async fn rejected_fallback_does_not_bind_an_endpoint() {
        let root = private_tempdir().unwrap();
        let fallback = chan_shell::control_socket_fallback_dir_at(root.path());
        std::fs::create_dir(&fallback).unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o777)).unwrap();
        let mut rejected = Vec::new();
        let selected = chan_shell::control_socket_dir_at(None, root.path(), |err| {
            rejected.push(err.to_string())
        });
        assert_eq!(selected, fallback);
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        let socket = selected.join("chan-mcp-refused.sock");
        let error = match start(socket.clone(), ready_with(gone_tenant(|| async { None }))) {
            Ok(_) => panic!("bound an MCP endpoint in an unsafe fallback"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(&fallback.display().to_string()));
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn systemd_style_xdg_directory_is_used_without_fallback() {
        let xdg = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        assert_eq!(
            chan_shell::control_socket_dir_at(Some(xdg.path()), root.path(), |err| panic!("{err}")),
            xdg.path()
        );
        assert!(!chan_shell::control_socket_fallback_dir_at(root.path()).exists());
        let path = xdg.path().join("chan-control-systemd.sock");
        let _listener = start(path.clone(), ready_with(gone_tenant(|| async { None }))).unwrap();
        assert!(path.exists());
    }

    async fn read_rpc<R: tokio::io::AsyncBufRead + Unpin>(read: &mut R) -> serde_json::Value {
        let mut line = String::new();
        assert_ne!(read.read_line(&mut line).await.unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    /// A tenant's bridge while a reset or an import holds the workspace
    /// cell, held at the swap's session close: a hosted `read_file` answers
    /// busy at once and takes no workspace; `list_files` enters the
    /// resolver, waits there for the swap's end and answers then; and a
    /// `read_file` after the swap serves what the swap's close flushed.
    async fn hosted_and_resolver_calls_during_workspace_swap(import: bool) {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text("live.md", "original").unwrap();
            workspace.stop_open_recovery();
            let weak = Arc::downgrade(&workspace);
            let serve = chan_library::ServeConfig {
                addr: ([127, 0, 0, 1], 0).into(), prefix: "/workspace".into(),
                no_token: true, idle_timeout: None, open_browser: false,
                search_aggression: None, verbose: false, settings_disabled: false,
            };
            let mut artifacts = crate::build_app(library, workspace, &serve,
                Default::default(), chan_library::UnserveMode::Unsupported, None).await.unwrap();
            artifacts.tasks.shutdown().await;
            drop(artifacts.mcp_bridge.take());
            let state = artifacts.state.clone();
            let workspace = state.workspace.test_workspace().unwrap();
            let archive_dir = private_tempdir().unwrap();
            let archive = if import {
                let path = archive_dir.path().join("metadata.tar.zst");
                state.workspace.test_library().export_metadata_archive(state.workspace.test_root(), &path,
                    chan_workspace::MetadataExportOptions { chan_version: "test".into() }).unwrap();
                Some(std::fs::read(path).unwrap())
            } else {
                None
            };
            let doc = state.workspace.test_docs().attach(&workspace, "live.md", "window", None).await.unwrap();
            doc.session().apply_replace("writer", "flushed content").unwrap();
            drop(workspace);
            let resolver_cell = state.workspace_cell.clone();
            let probe = Arc::new(std::sync::Mutex::new(None));
            let resolver_probe = probe.clone();
            let factory = McpServerFactory::test_hosted(move || {
                if let Some(entered) = resolver_probe.lock().unwrap().take() {
                    let entered: tokio::sync::oneshot::Sender<()> = entered;
                    entered.send(()).unwrap();
                }
                let cell = Arc::clone(&resolver_cell);
                async move { cell.read().await.as_ref().map(|cell| cell.workspace.clone()) }
            }, Arc::downgrade(&state));
            let bridge = start(pick_socket_path(), ready_with(factory)).unwrap();
            let client = tokio::net::UnixStream::connect(bridge.socket_path()).await.unwrap();
            let (read, mut write) = client.into_split();
            let mut read = BufReader::new(read);
            let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "swap-test", "version": "0"}}});
            write.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
            assert_eq!(read_rpc(&mut read).await["result"]["serverInfo"]["name"], "chan");
            write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n").await.unwrap();
            assert_eq!(read_rpc(&mut read).await["id"], 2);
            let (entered, entry) = tokio::sync::oneshot::channel();
            *probe.lock().unwrap() = Some(entered);
            let (flushing, mut flush_started) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            crate::routes::install_test_session_close_gate(state.workspace.test_root(), flushing, released);
            let app = axum::Router::new()
                .route("/reset", axum::routing::post(crate::path_gate::lifecycle::storage::api_storage_reset))
                .route("/import", axum::routing::post(crate::path_gate::lifecycle::metadata::api_metadata_import))
                .with_state(state.clone());
            let request = || if let Some(archive) = &archive {
                let mut body = b"--import\r\nContent-Disposition: form-data; name=\"rescan\"\r\n\r\nfalse\r\n--import\r\nContent-Disposition: form-data; name=\"file\"; filename=\"metadata.tar.zst\"\r\n\r\n".to_vec();
                body.extend_from_slice(archive);
                body.extend_from_slice(b"\r\n--import--\r\n");
                Request::post("/import").header("content-type", "multipart/form-data; boundary=import")
                    .body(Body::from(body)).unwrap()
            } else {
                Request::post("/reset").header("content-type", "application/json")
                    .body(Body::from(r#"{"mode":"workspace"}"#)).unwrap()
            };
            // The swap answers busy before its session close while another
            // owner holds the workspace (the tasks `build_app` started wind
            // down on this runtime, and one can take a reference after the
            // route's count), and a client retries that answer. The gate
            // stays installed until an attempt reaches the close. How many
            // busy answers come first is how long those tasks take to wind
            // down, which a loaded host stretches; only a swap that never
            // reaches its close, busy for half the hang guard, is red.
            let retrying_until = tokio::time::Instant::now() + HANG_GUARD / 2;
            let mut retries = 0;
            let swapping = loop {
                let mut swapping =
                    tokio::spawn(crate::path_gate::top_level(app.clone().oneshot(request())));
                tokio::select! {
                    biased;
                    started = &mut flush_started => {
                        started.unwrap();
                        break swapping;
                    }
                    answer = &mut swapping => {
                        let status = answer.unwrap().unwrap().status();
                        assert!(
                            status == StatusCode::CONFLICT
                                && tokio::time::Instant::now() < retrying_until,
                            "the swap answered {status} before its session close after {retries} retries"
                        );
                        retries += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            };
            assert!(state.workspace_cell.try_read().is_err());
            assert_eq!(weak.strong_count(), 1);
            let request = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "live.md"}}});
            write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            // The swap holds the cell until the test lets its close go, so
            // a read that waits for the cell answers only after that: past
            // the bound the test lets the swap go and takes the answer that
            // comes then; the assertion shows whether the swap still held
            // the cell and the old workspace when it came.
            let busy = {
                let reading = read_rpc(&mut read);
                tokio::pin!(reading);
                match tokio::time::timeout(HANG_GUARD / 4, &mut reading).await {
                    Ok(busy) => busy,
                    Err(_) => {
                        release.send(()).unwrap();
                        reading.await
                    }
                }
            };
            let swap_holds_the_cell = state.workspace_cell.try_read().is_err();
            assert_eq!(
                (
                    &busy["id"],
                    &busy["error"]["data"]["code"],
                    weak.strong_count(),
                    swap_holds_the_cell,
                ),
                (&serde_json::json!(3), &serde_json::json!("path_busy"), 1, true),
                "the hosted read during the swap: (its id, its answer's code, the old \
                 workspace's owners, whether the swap still held the cell): {busy}"
            );
            let request = serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {"name": "list_files", "arguments": {}}});
            write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            tokio::select! {
                entered = entry => entered.unwrap(),
                reply = read_rpc(&mut read) => panic!("list_files answered during the swap: {reply}"),
            }
            assert_eq!(weak.strong_count(), 1);
            release.send(()).unwrap();
            let response = swapping.await.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(state.workspace.test_workspace().is_ok(), "swap left the tenant without a workspace");
            let listed = read_rpc(&mut read).await;
            let listing = listed["result"]["content"][0]["text"].as_str()
                .unwrap_or_else(|| panic!("list_files lost the replacement workspace: {listed}"));
            assert!(
                listed["id"] == 4 && listing.contains("live.md"),
                "list_files after the swap: {listed}"
            );
            let request = serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "live.md"}}});
            write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
            let reply = read_rpc(&mut read).await;
            let text = reply["result"]["content"][0]["text"].as_str()
                .unwrap_or_else(|| panic!("the hosted read lost the replacement workspace: {reply}"));
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(value["content"], "flushed content", "the read bypassed the flush window: {reply}");
            assert_eq!(weak.strong_count(), 0);
            drop(bridge);
            if let Some(cell) = artifacts.state.workspace_cell.write().await.take() {
                cell.indexer.cancel();
                cell.workspace.stop_open_recovery();
            };
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    #[tokio::test]
    async fn mcp_reset_answers_hosted_reads_busy_and_waits_resolver_tools() {
        hosted_and_resolver_calls_during_workspace_swap(false).await;
    }

    #[tokio::test]
    async fn mcp_import_answers_hosted_reads_busy_and_waits_resolver_tools() {
        hosted_and_resolver_calls_during_workspace_swap(true).await;
    }

    /// A key chan-llm would not take as a base's path (a drive-like name,
    /// a valid name on Unix) is served by a tenant's bridge on each surface
    /// with no base and no time: a cold file's bytes, then a live document's
    /// head. A base supplied with a read or a write is stale there, with no
    /// base to name, and the write applies nothing; a write naming nothing
    /// lands, answered with neither a base nor a time.
    #[tokio::test]
    async fn hosted_reads_serve_drive_like_unix_names_without_base() {
        use super::hosted_tests::{Client, Tenant};
        use serde_json::json;
        tokio::time::timeout(HANG_GUARD, async {
            let tenant = Tenant::build(&[("C:notes.md", "cold\n")]).await;
            let file = || std::fs::read_to_string(tenant.root.path().join("C:notes.md")).unwrap();
            let mut client = Client::connect(&tenant.socket()).await;
            client.initialize().await;
            let other = json!({"path": "notes.md", "epoch": "0".repeat(32), "version": 0,
                "checkpoint": null});
            let path = "C:notes.md";
            let read = json!({"path": path});
            let read_on_a_base = json!({"path": path, "expected_base": other});
            let write_on_a_base =
                json!({"path": path, "content": "based\n", "expected_base": other});
            let mut seen = Vec::new();
            seen.push(("cold read", client.call("read_file", read.clone()).await));
            seen.push((
                "cold read, a base",
                client.call("read_file", read_on_a_base.clone()).await,
            ));
            seen.push((
                "cold write, a base",
                client.call("write_file", write_on_a_base.clone()).await,
            ));
            seen.push(("the cold file kept", Ok(json!(file()))));
            let write = json!({"path": path, "content": "written\n"});
            seen.push(("cold write", client.call("write_file", write).await));
            seen.push(("the cold file written", Ok(json!(file()))));

            let workspace = tenant.workspace();
            let doc = tenant
                .state()
                .workspace
                .test_docs()
                .attach(&workspace, path, "window", None)
                .await
                .unwrap();
            drop(workspace);
            doc.session().apply_replace("writer", "live\n").unwrap();
            let head = || json!(doc.session().http_read_view().content);
            seen.push(("live read", client.call("read_file", read.clone()).await));
            seen.push((
                "live read, a base",
                client.call("read_file", read_on_a_base).await,
            ));
            seen.push((
                "live write, a base",
                client.call("write_file", write_on_a_base).await,
            ));
            seen.push(("the head kept", Ok(head())));
            let write = json!({"path": path, "content": "hosted\n"});
            seen.push(("live write", client.call("write_file", write).await));
            seen.push(("the head written", Ok(head())));

            let stale = Err(json!({"code": "stale_base", "current_base": null}));
            let seen: Vec<_> = seen
                .into_iter()
                .map(|(arm, answer)| (arm, answer.map_err(|error| error["data"].clone())))
                .collect();
            let owed = vec![
                (
                    "cold read",
                    Ok(json!({"path": path, "content": "cold\n", "size": 5})),
                ),
                ("cold read, a base", stale.clone()),
                ("cold write, a base", stale.clone()),
                ("the cold file kept", Ok(json!("cold\n"))),
                ("cold write", Ok(json!({"path": path, "bytes_written": 8}))),
                ("the cold file written", Ok(json!("written\n"))),
                (
                    "live read",
                    Ok(json!({"path": path, "content": "live\n", "size": 5})),
                ),
                ("live read, a base", stale.clone()),
                ("live write, a base", stale),
                ("the head kept", Ok(json!("live\n"))),
                ("live write", Ok(json!({"path": path, "bytes_written": 7}))),
                ("the head written", Ok(json!("hosted\n"))),
            ];
            assert_eq!(
                seen, owed,
                "each arm: a tool's answer (an error by its data), or the file or the head after it"
            );
            drop(doc);
            tenant.end().await;
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    /// How many times an MCP release pin times its release beside the
    /// client, each in turn with the same release where no session can
    /// reach the workspace; it compares the fastest release with the median
    /// control.
    const RELEASE_PAIRS: usize = 5;

    /// An initialized MCP session that stays connected and idle keeps no
    /// owner of the workspace cell: the workspace is let go as soon as the
    /// cell drops it, at the pace of the same workspace let go where no
    /// session can reach it. Each turn connects a session of its own while
    /// the cell holds the workspace, so a session that pins what it found
    /// pins it in every turn.
    #[tokio::test]
    async fn mcp_idle_initialized_session_does_not_pin_the_workspace_cell() {
        use crate::path_gate::doc_sessions::held_cell;
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let cell = Arc::new(std::sync::Mutex::new(None::<Arc<chan_workspace::Workspace>>));
            let bridge_cell = cell.clone();
            let handle = start(
                pick_socket_path(),
                ready_with(gone_tenant(move || {
                    std::future::ready(bridge_cell.lock().unwrap().clone())
                })),
            )
            .unwrap();
            let mut released = Vec::new();
            let mut controls = Vec::new();
            for _ in 0..RELEASE_PAIRS {
                let unreached = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&unreached);
                let lock_dir = unreached.paths().lock.clone();
                let dropped = std::time::Instant::now();
                drop(unreached);
                controls.push(
                    let_go_since(&weak, &lock_dir, dropped)
                        .await
                        .expect("fixture: a workspace no session reaches was not let go"),
                );

                let workspace = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&workspace);
                let lock_dir = workspace.paths().lock.clone();
                *cell.lock().unwrap() = Some(workspace);
                let client = tokio::net::UnixStream::connect(handle.socket_path()).await.unwrap();
                let (read, mut write) = client.into_split();
                let mut read = BufReader::new(read);
                let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                        "clientInfo": {"name": "cell-lifetime-test", "version": "0"}}});
                write.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                read.read_line(&mut reply).await.unwrap();
                let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply["result"]["serverInfo"]["name"], "chan");
                write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n").await.unwrap();
                let mut reply = String::new();
                read.read_line(&mut reply).await.unwrap();
                assert_eq!(serde_json::from_str::<serde_json::Value>(&reply).unwrap()["id"], 2);
                // The client stays connected and idle until after this wait,
                // so a session that pins the workspace pins it past the guard.
                let dropped = std::time::Instant::now();
                drop(cell.lock().unwrap().take());
                released.push(
                    let_go_since(&weak, &lock_dir, dropped)
                        .await
                        .expect("idle MCP session retains the workspace cell's owner"),
                );
                drop((read, write));
            }
            let (released, control) = (held_cell::fastest(released), held_cell::median(controls));
            assert!(
                held_cell::at_the_controls_pace(released, control),
                "an idle MCP session kept the workspace cell's owner: it was let go \
                 {released:?} after the cell at the fastest, against {control:?} with no session"
            );
            let _reopened = library.open_workspace(root.path()).unwrap();
            drop(handle);
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    /// Dropping the bridge's handle, as unmount does, lets go of a silent
    /// client's workspace: the client stays connected and says nothing, and
    /// the workspace is let go at the pace of the same unmount with no
    /// client, timed in turn with it.
    #[tokio::test]
    async fn mcp_unmount_releases_a_silent_clients_workspace() {
        use crate::path_gate::doc_sessions::held_cell;
        let config = private_tempdir().unwrap();
        let root = private_tempdir().unwrap();
        let library = chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let mut released = Vec::new();
        let mut controls = Vec::new();
        for _ in 0..RELEASE_PAIRS {
            // Each pair has its own hang guard; setup and release work from
            // earlier pairs must not consume a later pair's guard.
            let (release, control) = tokio::time::timeout(HANG_GUARD, async {
                let unreached = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&unreached);
                let lock_dir = unreached.paths().lock.clone();
                let handle = start(
                    pick_socket_path(),
                    ready_with(gone_tenant(move || {
                        std::future::ready(Some(unreached.clone()))
                    })),
                )
                .unwrap();
                let unmounted = std::time::Instant::now();
                drop(handle);
                let control = let_go_since(&weak, &lock_dir, unmounted)
                    .await
                    .expect("fixture: an unmount with no client kept its workspace");

                let workspace = library.open_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&workspace);
                let lock_dir = workspace.paths().lock.clone();
                let handle = start(
                    pick_socket_path(),
                    ready_with(gone_tenant(move || {
                        std::future::ready(Some(workspace.clone()))
                    })),
                )
                .unwrap();
                let client = tokio::net::UnixStream::connect(handle.socket_path())
                    .await
                    .unwrap();
                handle.accepted.acquire().await.unwrap().forget();
                // The silent client stays connected until after this wait, so
                // a session the unmount does not stop keeps the workspace
                // past the guard.
                let unmounted = std::time::Instant::now();
                drop(handle);
                let Some(release) = let_go_since(&weak, &lock_dir, unmounted).await else {
                    panic!(
                        "MCP client retains {} workspace handles",
                        weak.strong_count()
                    );
                };
                drop(client);
                (release, control)
            })
            .await
            .expect("the unmount probe pair did not end within its hang guard");
            released.push(release);
            controls.push(control);
        }
        let (released, control) = (held_cell::fastest(released), held_cell::median(controls));
        assert!(
            held_cell::at_the_controls_pace(released, control),
            "the unmount let a silent client's workspace go {released:?} after it at \
             the fastest, against {control:?} with no client"
        );
        let _reopened = library.open_workspace(root.path()).unwrap();
    }

    // Dropping the bridge's handle, as unmount does, cancels the requests of
    // its sessions: a tool body already running stops at its next walked
    // entry and drops its workspace.
    #[tokio::test]
    async fn mcp_unmount_stops_a_running_tool_body_inside_its_walk() {
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library =
                chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.stop_open_recovery();
            workspace.create_dir("notes").unwrap();
            workspace.write_text("notes/a.md", "a").unwrap();
            let weak = Arc::downgrade(&workspace);
            let lock_dir = workspace.paths().lock.clone();
            let mut hold = chan_llm::mcp::test_hooks::arm_tool_hold(workspace.root().to_path_buf());
            let resolver = weak.clone();
            let handle = start(
                pick_socket_path(),
                ready_with(gone_tenant(move || std::future::ready(resolver.upgrade()))),
            )
            .unwrap();
            let client = tokio::net::UnixStream::connect(handle.socket_path())
                .await
                .unwrap();
            let (read, mut write) = client.into_split();
            let mut read = BufReader::new(read);
            let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "unmount-cancel-test", "version": "0"}}});
            write
                .write_all(format!("{initialize}\n").as_bytes())
                .await
                .unwrap();
            assert_eq!(
                read_rpc(&mut read).await["result"]["serverInfo"]["name"],
                "chan"
            );
            let call = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "list_files", "arguments": {"prefix": "notes"}}});
            write
                .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                .await
                .unwrap();
            write
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();
            let cancel = hold.entered().await;
            drop(handle);
            // The body stays held inside its walk until the token is seen,
            // so the cancel has to reach it while it runs.
            tokio::time::timeout(HANG_GUARD / 3, async {
                while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("unmount did not reach the running request's token");
            hold.release();
            assert_eq!(hold.answered().await, Err("request cancelled".to_string()));
            assert_eq!(
                weak.strong_count(),
                1,
                "the stopped body kept its workspace"
            );
            drop(workspace);
            tokio::time::timeout(HANG_GUARD / 3, async {
                while weak.strong_count() != 0 || !chan_workspace::lock::is_free(&lock_dir) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the workspace was not released after the body stopped");
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    struct SocketObservingBuilder(tokio::sync::mpsc::UnboundedSender<PathBuf>);

    #[async_trait::async_trait]
    impl chan_library::TenantBuilder for SocketObservingBuilder {
        async fn build_workspace(
            &self,
            library: chan_workspace::Library,
            workspace: Arc<chan_workspace::Workspace>,
            config: &chan_library::ServeConfig,
            desktop: chan_library::desktop_window_ops::DesktopBridge,
            unserve: chan_library::UnserveMode,
            control_identity: Option<String>,
        ) -> Result<chan_library::TenantArtifacts, chan_library::Error> {
            let artifacts = crate::build_app(
                library,
                workspace,
                config,
                desktop,
                unserve,
                control_identity,
            )
            .await?;
            self.0
                .send(
                    artifacts
                        .mcp_bridge
                        .as_ref()
                        .unwrap()
                        .socket_path()
                        .to_path_buf(),
                )
                .unwrap();
            Ok(crate::into_tenant_artifacts(artifacts))
        }

        async fn build_terminal(
            &self,
            _library: chan_workspace::Library,
            _config: &chan_library::ServeConfig,
            _desktop: chan_library::desktop_window_ops::DesktopBridge,
            _unserve: chan_library::UnserveMode,
            _options: chan_library::TerminalTenantOptions,
            _control_identity: Option<String>,
        ) -> Result<chan_library::TenantArtifacts, chan_library::Error> {
            unreachable!("workspace-only test")
        }
    }

    #[tokio::test]
    async fn mcp_unmount_closes_hosted_sessions_before_waiting_for_the_flock() {
        tokio::time::timeout(HANG_GUARD, async {
            let config = private_tempdir().unwrap();
            let root = private_tempdir().unwrap();
            let library =
                chan_workspace::Library::open_at(config.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let (sockets, mut socket_rx) = tokio::sync::mpsc::unbounded_channel();
            let host = Arc::new(chan_library::WorkspaceHost::new(
                library,
                Arc::new(SocketObservingBuilder(sockets)),
            ));
            // A close whose teardown is still held at its budget answers
            // that the workspace is still releasing, which is how a close
            // that waits on the MCP client's flock reads here: that client
            // stays connected through the close. The budget is set past any
            // teardown's cost on a loaded host, so only that wait reaches it.
            // The ordering in the name is read as "completes inside the
            // release budget with the client connected".
            host.test_set_shutdown_release_budget(HANG_GUARD / 4);
            let serve = chan_library::ServeConfig {
                addr: ([127, 0, 0, 1], 0).into(),
                prefix: "/workspace".into(),
                no_token: true,
                idle_timeout: None,
                open_browser: false,
                search_aggression: None,
                verbose: false,
                settings_disabled: false,
            };
            host.open_registered_workspace(root.path(), serve.clone())
                .await
                .unwrap();
            for initialized in [false, true] {
                let socket = socket_rx.recv().await.unwrap();
                let workspace = host.live_workspace(root.path()).unwrap();
                let weak = Arc::downgrade(&workspace);
                let lock_dir = workspace.paths().lock.clone();
                let mut client = tokio::net::UnixStream::connect(socket).await.unwrap();
                let initialize = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "close-test", "version": "0"}
                    }
                });
                client.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
                let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply["result"]["serverInfo"]["name"], "chan");
                if initialized {
                    client.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n").await.unwrap();
                    let mut reply = String::new();
                    BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
                    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
                    assert_eq!(reply["id"], 2);
                    assert!(reply.get("result").is_some(), "{reply}");
                }
                drop(workspace);
                let close_started = std::time::Instant::now();
                let closed = host.close_workspace_for_root(root.path(), false).await;
                eprintln!(
                    "mcp_hosted_close initialized={initialized} elapsed_us={}",
                    close_started.elapsed().as_micros()
                );
                assert!(
                    matches!(&closed, Ok(outcome) if outcome.completed()),
                    "close waited for an MCP client's flock past its release budget: {closed:?}"
                );
                assert_eq!(weak.strong_count(), 0);
                assert!(chan_workspace::lock::is_free(&lock_dir));
                host.open_registered_workspace(root.path(), serve.clone())
                    .await
                    .unwrap();
                drop(client);
            }
            assert!(host
                .close_workspace_for_root(root.path(), false)
                .await
                .unwrap()
                .completed());
        })
        .await
        .expect("the test body did not end within its hang guard");
    }

    #[tokio::test]
    async fn proxy_connect_falls_back_to_live_socket_when_configured_socket_is_stale() {
        let dir = private_tempdir().unwrap();
        let preferred = dir.path().join("chan-mcp-stale.sock");
        let live = dir
            .path()
            .join(format!("chan-mcp-{}-fallback.sock", std::process::id()));
        let listener = tokio::net::UnixListener::bind(&live).unwrap();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await.unwrap();
        });

        let client = connect_mcp_in(&preferred, [dir.path()]).await.unwrap();
        drop(client);
        accept.await.unwrap();
    }

    #[test]
    fn fallback_candidates_require_owned_socket_nodes() {
        let dir = private_tempdir().unwrap();
        let preferred = dir.path().join("chan-mcp-stale.sock");
        let real = dir.path().join("chan-mcp-real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();
        let file = dir.path().join("chan-mcp-file.sock");
        std::fs::write(&file, "not a socket").unwrap();
        let link = dir.path().join("chan-mcp-link.sock");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            mcp_socket_fallback_candidates_in([dir.path()], &preferred),
            vec![real]
        );
    }

    #[test]
    fn fallback_candidates_reject_a_different_owner_without_chown() {
        let dir = private_tempdir().unwrap();
        let preferred = dir.path().join("chan-mcp-stale.sock");
        let real = dir.path().join("chan-mcp-real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        assert_eq!(
            mcp_socket_fallback_candidates_for_uid([dir.path()], &preferred, uid),
            vec![real.clone()]
        );
        assert_eq!(
            mcp_socket_fallback_candidates_for_uid([dir.path()], &preferred, uid ^ 1),
            Vec::<PathBuf>::new()
        );
    }

    #[tokio::test]
    async fn proxy_primary_requires_an_owned_socket_node() {
        let dir = private_tempdir().unwrap();
        let real = dir.path().join("chan-mcp-real.sock");
        let listener = tokio::net::UnixListener::bind(&real).unwrap();
        let link = dir.path().join("chan-mcp-link.sock");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let client = connect_mcp_in(&real, [dir.path()]).await.unwrap();
        let _ = listener.accept().await.unwrap();
        drop(client);
        let result = connect_mcp_in(&link, [dir.path()]).await;
        assert!(result.is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn proxy_connect_searches_the_fallback_only_without_a_valid_runtime_directory() {
        let root = private_tempdir().unwrap();
        let fallback = chan_shell::control_socket_fallback_dir_at(root.path());
        chan_shell::ensure_control_socket_dir(&fallback).unwrap();
        let live = fallback.join("chan-mcp-live.sock");
        let listener = tokio::net::UnixListener::bind(&live).unwrap();
        let unsafe_xdg = root.path().join("unsafe-runtime");
        std::fs::create_dir(&unsafe_xdg).unwrap();
        std::fs::set_permissions(&unsafe_xdg, std::fs::Permissions::from_mode(0o777)).unwrap();

        // A server of a valid runtime directory's environment binds in it,
        // never in the fallback, so a live socket there is not this proxy's.
        let xdg = private_tempdir().unwrap();
        let stale = xdg.path().join("chan-mcp-stale.sock");
        let dirs = mcp_socket_fallback_dirs_from(&stale, Some(xdg.path()), root.path());
        let refused = connect_mcp_in(&stale, dirs).await;
        assert!(
            refused.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "the proxy left a valid runtime directory for the fallback"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err(),
            "the fallback server was reached"
        );

        let configured = private_tempdir().unwrap();
        let stale = configured.path().join("chan-mcp-stale.sock");
        for xdg in [None, Some(unsafe_xdg.as_path())] {
            let dirs = mcp_socket_fallback_dirs_from(&stale, xdg, root.path());
            let client = connect_mcp_in(&stale, dirs).await.unwrap();
            let _ = tokio::time::timeout(HANG_GUARD, listener.accept())
                .await
                .expect("the fallback server was not reached")
                .unwrap();
            drop(client);
        }
    }

    #[test]
    fn fallback_dirs_name_the_configured_directory_then_the_searched_ones_once() {
        let root = private_tempdir().unwrap();
        let configured = Path::new("/configured");
        let xdg = root.path().join("runtime");
        std::fs::create_dir(&xdg).unwrap();
        std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o700)).unwrap();
        let unsafe_xdg = root.path().join("unsafe-runtime");
        std::fs::create_dir(&unsafe_xdg).unwrap();
        std::fs::set_permissions(&unsafe_xdg, std::fs::Permissions::from_mode(0o777)).unwrap();
        let fallback = chan_shell::control_socket_fallback_dir_at(root.path());
        let dirs = |socket_dir: &Path, xdg: Option<&Path>| {
            mcp_socket_fallback_dirs_from(&socket_dir.join("chan-mcp-old.sock"), xdg, root.path())
        };

        assert_eq!(dirs(configured, None), [configured]);
        assert!(
            !fallback.exists(),
            "naming the directories created {}",
            fallback.display()
        );

        chan_shell::ensure_control_socket_dir(&fallback).unwrap();
        let (xdg, unsafe_xdg, fallback) = (xdg.as_path(), unsafe_xdg.as_path(), fallback.as_path());
        assert_eq!(dirs(configured, Some(xdg)), [configured, xdg]);
        assert_eq!(dirs(xdg, Some(xdg)), [xdg]);
        assert_eq!(dirs(configured, None), [configured, fallback]);
        assert_eq!(dirs(configured, Some(unsafe_xdg)), [configured, fallback]);
        assert_eq!(dirs(fallback, None), [fallback]);
    }
}

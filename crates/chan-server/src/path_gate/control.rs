//! The control socket's way to its tenant's workspace and scope, and the
//! open of a path that the socket and `POST /api/open` share.
//!
//! The socket's context holds a [`ControlAdapter`] and nothing else of the
//! tenant. A command that needs the workspace reaches it as a
//! [`WorkspaceCommand`], from the point where it first needs it, through
//! [`dispatch_workspace`], which looks at the tenant's cell once and
//! without waiting: a command that reads the workspace runs on that view,
//! and the open of a path in the workspace it pins. What the socket may do
//! with the scope the tenant is served in, it does through the adapter's
//! projections: the process's identity, the close of what the process
//! serves and the host's windows and tunnels.
//!
//! # The open of a path
//!
//! A request names an absolute path. One probe ([`probe_open`]) resolves it
//! against the workspace's root and says whether it stays in the workspace
//! or leaves it. A path that leaves is handed to the host, which opens it
//! in a standalone window ([`forward_open`]), and nothing of the workspace
//! is touched. A path that stays is opened by the local body
//! ([`open_path`]) on what the probe found, so a request is judged against
//! the tree once: an entry that exists is queued for the asking window as
//! what it is, and a missing file is created under a path admission and
//! then queued.
//!
//! [`open_for_control`] is the control socket's open on a workspace tenant,
//! from the probe on. The HTTP row's resolver runs the probe and the
//! forward itself, and its operation the local body.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use chan_library::UnserveScope;
use chan_shell::{ControlResponse, Identity, ServeKind, TabDestination};
use chan_workspace::Workspace;
use tokio::sync::broadcast;

use super::op::OpRefused;
use super::read::WorkspaceReadView;
use super::TenantWorkspace;
use crate::control_socket::{
    describe_outside_open, parent_rel, queue_open, read_command, require_connected_window,
    send_window_command_if_live, ControlDeps, OpenTarget, ReadCommand, WindowCommand,
};
use crate::session_presence::SessionRegistry;
use crate::state::{AppState, StateAccessError};

mod scope;

#[cfg(test)]
pub(crate) use self::scope::handle_unserve;
use self::scope::CloseHandle;
pub(crate) use self::scope::WindowHost;
#[cfg(all(test, unix))]
pub(crate) use self::scope::{host_unserve_bound, HOST_UNSERVE_TEST_BOUND, HOST_UNSERVE_TIMEOUT};

/// The control socket's one way to its tenant's workspace and scope: what
/// the socket's context holds of the tenant. Clones share the tenant.
///
/// It hands out no workspace, cell or scope. A command that needs the
/// workspace goes through [`dispatch_workspace`], and what the socket may
/// do with the scope is the projections here.
#[derive(Clone)]
pub(crate) struct ControlAdapter {
    tenant: TenantWorkspace,
}

impl ControlAdapter {
    /// The adapter of `tenant`: built where a tenant is assembled, for the
    /// control socket that tenant starts.
    pub(in crate::path_gate) fn new(tenant: TenantWorkspace) -> Self {
        Self { tenant }
    }

    /// This process's identity as `chan ps` and `chan close` read it: what
    /// it serves as (`kind`), its library and, where the tenant's cell holds
    /// a workspace, that workspace's canonical root and metadata key. Both
    /// are absent only for an empty cell.
    ///
    /// It waits for a cell a reset or an import holds, where every other
    /// look at the cell answers busy at once, and lets the cell's guard go
    /// before it builds the answer.
    pub(crate) async fn identity(&self, kind: ServeKind, library_id: Option<String>) -> Identity {
        // Waits for a held cell, without a thread: the CLI finds the
        // process that serves a workspace by the root and key answered
        // here, so a busy answer, or one with no workspace, would hide
        // this process for as long as a reset or an import lasts.
        let workspace_identity = {
            let guard = self.tenant.cell.read().await;
            guard.as_ref().map(|cell| {
                (
                    cell.workspace.canonical_root().to_path_buf(),
                    cell.workspace.metadata_key().to_string(),
                )
            })
        };
        Identity {
            kind,
            version: env!("CARGO_PKG_VERSION").to_string(),
            // Lets a caller that reached this socket by name-scanning
            // (stable devserver sockets carry no pid in the filename)
            // confirm which process it landed on.
            pid: std::process::id(),
            library_id,
            workspace_root: workspace_identity.as_ref().map(|(root, _)| root.clone()),
            metadata_key: workspace_identity.map(|(_, key)| key),
        }
    }

    /// Whether the tenant is a standalone serve's, which stops by its own
    /// shutdown signal, and not a host's.
    pub(crate) fn serves_standalone(&self) -> bool {
        matches!(self.tenant.scope, UnserveScope::Standalone { .. })
    }

    /// The close of whatever this process serves. The handle takes the
    /// scope and nothing else of the tenant, so a connection that keeps it
    /// past its context keeps no tenant alive.
    pub(crate) fn close_handle(&self) -> CloseHandle {
        CloseHandle {
            scope: self.tenant.scope.clone(),
        }
    }

    /// The tenant's host, upgraded once for a command's several calls: none
    /// for a standalone serve, for a tenant no host serves and for a host
    /// that is gone.
    pub(crate) fn window_host(&self) -> Option<WindowHost> {
        match &self.tenant.scope {
            UnserveScope::Host(weak) => weak.upgrade().map(WindowHost),
            UnserveScope::Standalone { .. } | UnserveScope::Unsupported => None,
        }
    }
}

#[cfg(test)]
impl ControlAdapter {
    /// The adapter of `tenant`, as the tenant's builder makes it: for a test
    /// that builds a socket's context over a state's own tenant.
    pub(crate) fn test_of(tenant: &TenantWorkspace) -> Self {
        Self::new(tenant.clone())
    }
}

#[cfg(all(test, unix))]
impl ControlAdapter {
    /// An adapter over a tenant of its own around `cell`, for a test that
    /// holds a bare cell: an open gate, registries of its own, no host, the
    /// root of the workspace the cell holds now (none for an empty or a
    /// held cell), and a library that lists no workspace, opened over a
    /// registry file that does not exist and is never written.
    pub(crate) fn test_over_cell(cell: Arc<super::WorkspaceCellLock>) -> Self {
        let gate = super::PathGate::enabled();
        let root = cell
            .try_read()
            .ok()
            .and_then(|cell| {
                cell.as_ref()
                    .map(|cell| cell.workspace.root().to_path_buf())
            })
            .unwrap_or_default();
        let registry = tempfile::tempdir().expect("a directory for an unwritten registry");
        let library = chan_workspace::Library::open_at(registry.path().join("config.toml"))
            .expect("a library over no registry file");
        Self::new(TenantWorkspace::assemble(super::TenantParts {
            cell,
            root,
            library,
            gate: Arc::clone(&gate),
            docs: Arc::new(super::doc_sessions::DocRegistry::with_gate(Arc::clone(
                &gate,
            ))),
            scenes: Arc::new(super::scene_sessions::SceneRegistry::with_gate(Arc::clone(
                &gate,
            ))),
            provisional: Arc::default(),
            reopen_owed: Arc::default(),
            scope: UnserveScope::Unsupported,
        }))
    }

    /// This adapter with its tenant in `scope` in place of its own, every
    /// other part shared: what a test's context takes to reach a host or a
    /// standalone serve.
    pub(crate) fn test_with_scope(&self, scope: UnserveScope) -> Self {
        Self::new(self.tenant.test_with_scope(scope))
    }

    /// The cell of the adapter's tenant, for a test that builds a state
    /// over it or reads its workspace back.
    pub(crate) fn test_cell(&self) -> Arc<super::WorkspaceCellLock> {
        Arc::clone(&self.tenant.cell)
    }
}

/// A command of the control socket that needs the tenant's workspace, from
/// the point where it first needs it: the socket's own dispatch keeps what
/// the command checks before that, so the order of its refusals is the
/// socket's.
pub(crate) enum WorkspaceCommand {
    /// A command that reads the workspace and writes nothing of it: its
    /// body runs on the view the dispatch takes ([`read_command`]).
    Read(ReadCommand),
    /// `cs open` of `path` in the window `window_id` of a workspace tenant.
    Open {
        window_id: String,
        path: PathBuf,
        destination: Option<TabDestination>,
        focus: bool,
    },
}

/// Run `command` on the workspace of `adapter`'s tenant: the one entry of
/// every command of the control socket that needs it.
///
/// The command is given one view of the tenant's cell, taken without
/// waiting. A cell that has no view to give is the command's answer
/// ([`cell_refusal`]) before anything of the command runs. A reading
/// command is handed the view, to let go of when it has read what it
/// needs; the open keeps it for its own length.
pub(crate) async fn dispatch_workspace(
    adapter: &ControlAdapter,
    deps: ControlDeps<'_>,
    command: WorkspaceCommand,
) -> ControlResponse {
    match command {
        WorkspaceCommand::Read(read) => match adapter.tenant.read_view() {
            Ok(view) => read_command(view, deps, read).await,
            Err(error) => cell_refusal(error),
        },
        WorkspaceCommand::Open {
            window_id,
            path,
            destination,
            focus,
        } => {
            let view = match adapter.tenant.read_view() {
                Ok(view) => view,
                Err(error) => return cell_refusal(error),
            };
            answer(
                open_for_control(adapter, &view, deps, &window_id, &path, destination, focus).await,
            )
        }
    }
}

/// What a command answers where the tenant's cell has no view to give: the
/// sentence the HTTP handlers answer
/// ([`WORKSPACE_BUSY`](crate::error::WORKSPACE_BUSY)) for a held cell, and
/// what is wrong with the cell otherwise.
fn cell_refusal(error: StateAccessError) -> ControlResponse {
    ControlResponse::Error {
        message: match error {
            StateAccessError::Busy => crate::error::WORKSPACE_BUSY.to_string(),
            StateAccessError::Missing => "workspace cell unavailable".to_string(),
            StateAccessError::Reopening => crate::error::WORKSPACE_REOPENING.to_string(),
        },
    }
}

/// A command body's result as the socket answers it.
fn answer(result: Result<String, String>) -> ControlResponse {
    match result {
        Ok(message) => ControlResponse::Ok { message },
        Err(message) => ControlResponse::Error { message },
    }
}

/// The control socket reports a sentence. HTTP also carries the file route's
/// exact refusal, including its retry hint and error code.
#[derive(Debug)]
pub(crate) struct OpenError {
    message: String,
    response: Box<Response>,
}

impl OpenError {
    fn with_response(message: impl Into<String>, response: Response) -> Self {
        Self {
            message: message.into(),
            response: Box::new(response),
        }
    }

    /// The socket reports the route's own sentence, so the gate's busy
    /// answer, descriptor pressure and a failed look at the folders stay
    /// apart. The body is the small JSON error a file route builds.
    async fn admission(response: Response) -> Self {
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        let message = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|body| Some(body.get("error")?.as_str()?.to_owned()))
            .unwrap_or_else(|| format!("cannot admit file creation: {}", parts.status));
        let response = Response::from_parts(parts, axum::body::Body::from(bytes));
        Self::with_response(message, response)
    }

    fn frozen() -> Self {
        Self::with_response(
            crate::error::WORKSPACE_BUSY,
            crate::routes::editors_frozen_response("create"),
        )
    }

    fn create(rel: &str, error: chan_workspace::ChanError) -> Self {
        let message = format!("create {rel}: {error}");
        match error {
            // The launcher's Open refuses a binary name with a 400.
            chan_workspace::ChanError::NotEditableText(_) => message.into(),
            _ => Self::with_response(message, crate::error::err_from(&error)),
        }
    }
}

impl From<String> for OpenError {
    fn from(message: String) -> Self {
        let response = crate::error::err(axum::http::StatusCode::BAD_REQUEST, message.clone());
        Self::with_response(message, response)
    }
}

impl From<crate::routes::BlockingTaskFailed> for OpenError {
    fn from(failed: crate::routes::BlockingTaskFailed) -> Self {
        Self::with_response("open task failed", failed.into_response())
    }
}

impl IntoResponse for OpenError {
    fn into_response(self) -> Response {
        *self.response
    }
}

impl From<OpRefused> for OpenError {
    /// The operation's own refusal: the sentence is the one its HTTP answer
    /// carries.
    fn from(refused: OpRefused) -> Self {
        let message = match &refused {
            OpRefused::Identity => "operation identity mismatch".to_owned(),
            OpRefused::Busy => super::Busy.to_string(),
            OpRefused::State(StateAccessError::Busy) => crate::error::WORKSPACE_BUSY.to_owned(),
            OpRefused::State(StateAccessError::Reopening) => {
                crate::error::WORKSPACE_REOPENING.to_owned()
            }
            OpRefused::State(error @ StateAccessError::Missing) => error.to_string(),
        };
        Self::with_response(message, refused.into_response())
    }
}

/// The same content sniff as the editor's read route, both at first look
/// and when someone else has created the file we were about to create.
fn existing_open_target(workspace: &Workspace, rel: &str) -> chan_workspace::Result<OpenTarget> {
    if workspace.stat(rel)?.is_dir {
        Ok(OpenTarget::Browser(rel.to_owned()))
    } else if chan_workspace::fs_ops::is_editable_text(rel) || workspace.sniff_is_text(rel) {
        Ok(OpenTarget::Editor(rel.to_owned()))
    } else {
        Ok(OpenTarget::Reveal {
            dir: parent_rel(rel),
            select: rel.to_owned(),
        })
    }
}

/// What an open of a path in the workspace runs on: the window that asked,
/// what the request's probe found of the path, what to do with a file that
/// is missing, where in the window the tab goes and whether it takes the
/// focus, and the workspace the probe judged the path against.
pub(crate) struct OpenInput {
    pub(in crate::path_gate) window_id: String,
    pub(in crate::path_gate) resolved: Resolved,
    pub(in crate::path_gate) missing: chan_library::MissingPath,
    pub(in crate::path_gate) workspace: Arc<Workspace>,
    pub(in crate::path_gate) destination: Option<TabDestination>,
    pub(in crate::path_gate) focus: bool,
}

/// Shared by `POST /api/open` and `cs open`. Only a missing file that the
/// caller wants created needs a live tenant and a path admission.
///
/// It runs on what the request's one probe found of the path
/// ([`Resolved`]) and never asks the tree where the path lies: the name the
/// probe found is the name it stats, opens and creates, and a path the
/// probe could not name is refused in the probe's words.
pub(in crate::path_gate) async fn open_path(
    input: OpenInput,
    state: impl FnOnce() -> Option<Arc<AppState>>,
    session_registry: &Arc<SessionRegistry>,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, OpenError> {
    let OpenInput {
        window_id,
        resolved,
        missing,
        workspace,
        destination,
        focus,
    } = input;
    enum Plan {
        Open(OpenTarget),
        Create(String),
    }
    let plan = crate::routes::run_blocking("open", {
        let workspace = Arc::clone(&workspace);
        move || {
            let rel = resolved.0.map_err(|e| e.to_string())?;
            if rel.is_empty() {
                return Ok(Plan::Open(OpenTarget::Root));
            }
            let rel = crate::routes::session_path(&rel).map_err(|e| e.to_string())?;
            match existing_open_target(&workspace, &rel) {
                Ok(target) => Ok(Plan::Open(target)),
                Err(chan_workspace::ChanError::NotFound(_))
                    if missing == chan_library::MissingPath::Create =>
                {
                    Ok(Plan::Create(rel))
                }
                Err(error) => Err(format!("cannot open {rel}: {error}")),
            }
        }
    })
    .await??;
    match plan {
        Plan::Open(target) => queue_open(
            target,
            &window_id,
            destination,
            focus,
            session_registry,
            events_tx,
        )
        .map_err(OpenError::from),
        Plan::Create(rel) => {
            let state = state().ok_or_else(|| crate::error::WORKSPACE_BUSY.to_owned())?;
            let session_registry = Arc::clone(session_registry);
            let events_tx = events_tx.clone();
            // Once we start creating a file, a disconnect must not leave
            // the command that opens it behind.
            crate::routes::run_to_end("open", async move {
                let target = create_for_open(&state, workspace, rel, &window_id).await?;
                queue_open(
                    target,
                    &window_id,
                    destination,
                    focus,
                    &session_registry,
                    &events_tx,
                )
                .map_err(OpenError::from)
            })
            .await?
        }
    }
}

async fn create_for_open(
    state: &Arc<AppState>,
    workspace: Arc<Workspace>,
    rel: String,
    window_id: &str,
) -> Result<OpenTarget, OpenError> {
    use crate::path_gate::doc_sessions::Destination;
    use chan_workspace::ChanError;

    let (paths, folders) = match crate::routes::admit_create(state, &workspace, &rel).await {
        Ok(admitted) => admitted,
        Err(response) => return Err(OpenError::admission(response).await),
    };
    if crate::routes::editors_closing(state) {
        return Err(OpenError::frozen());
    }
    // Open resolved the parent. If it has gone away, leave its history
    // alone and do not recreate it.
    if !folders.missing.is_empty() {
        return Err(OpenError::create(
            &rel,
            ChanError::NotFound(format!("not found: {}", parent_rel(&rel))),
        ));
    }
    match state
        .doc_sessions
        .prepare_destination(&rel, &workspace, &paths.lease)
        .await
    {
        Err(ChanError::PathAlreadyExists(_)) => {}
        Err(error) => return Err(OpenError::create(&rel, error)),
        Ok(Destination::Occupied) => {
            return Err(OpenError::create(
                &rel,
                crate::path_gate::doc_sessions::DocRegistry::removal_unsettled(),
            ));
        }
        Ok(Destination::Frozen) => return Err(OpenError::frozen()),
        Ok(Destination::Ready) => {
            let reservation = state.self_writes.reserve_from(&rel, Some(window_id));
            let created = crate::routes::run_blocking("open", {
                let state = Arc::clone(state);
                let workspace = Arc::clone(&workspace);
                let rel = rel.clone();
                let cover = paths.lease.share();
                move || {
                    let _cover = cover;
                    #[cfg(test)]
                    crate::control_socket::open_tests::open_path_before_create(
                        workspace.root(),
                        &rel,
                    );
                    if crate::routes::editors_closing(&state) {
                        return None;
                    }
                    Some(workspace.create_file_in_existing(&rel, ""))
                }
            })
            .await;
            if !matches!(created, Ok(Some(Ok(())))) {
                state.self_writes.cancel(reservation);
            }
            match created? {
                Some(Ok(())) => return Ok(OpenTarget::Editor(rel)),
                Some(Err(ChanError::PathAlreadyExists(_))) => {}
                Some(Err(error)) => return Err(OpenError::create(&rel, error)),
                None => return Err(OpenError::frozen()),
            }
        }
    }
    // A competing create can win before preparation or at publication.
    // Re-stat the winner as it is, never replace it or claim its event.
    let cover = paths.lease.share();
    let target = crate::routes::run_blocking("open", move || {
        let _cover = cover;
        existing_open_target(&workspace, &rel)
            .map_err(|error| format!("cannot open {rel}: {error}"))
    })
    .await??;
    Ok(target)
}

/// `cs open` of `path` on a workspace tenant, from the probe on: `view` is
/// the dispatch's look at the tenant's cell, whose workspace the path is
/// judged against and opened in, the scope that serves `adapter`'s tenant
/// is where a path that leaves is forwarded, and `deps` holds the windows,
/// the events and the tenant's state, which hands itself over for a create
/// where the tenant still lives.
///
/// A path that leaves this workspace is not an error, it is a routing
/// fact: the machine that owns it is already serving a surface that can
/// show it. It is probed before the connected-window check, because the
/// escape goes to a different window than the caller's, and before any
/// resolution, which is the standalone tenant's job: a workspace tenant
/// never learns what a machine path means. A path that stays is opened on
/// the probe's own resolution of it.
async fn open_for_control(
    adapter: &ControlAdapter,
    view: &WorkspaceReadView,
    deps: ControlDeps<'_>,
    window_id: &str,
    path: &Path,
    destination: Option<TabDestination>,
    focus: bool,
) -> Result<String, String> {
    let (workspace, _) = view.pinned_in();
    let session_registry = deps.session_registry;
    let events_tx = deps.events_tx;
    let state = || deps.app_state.get()?.upgrade();
    let probe = probe_open(workspace.root(), path)
        .await
        .map_err(|error| error.to_string())?;
    let resolved = match probe {
        Probe::Inside(resolved) => resolved,
        Probe::Escapes => {
            return forward_open(
                &adapter.tenant,
                path,
                window_id,
                focus,
                chan_library::MissingPath::Create,
                session_registry,
                events_tx,
            )
            .await
            .map(|routed| routed.message)
            .map_err(|error| error.to_string());
        }
    };
    require_connected_window(session_registry, window_id)?;
    let input = OpenInput {
        window_id: window_id.to_owned(),
        resolved,
        missing: chan_library::MissingPath::Create,
        workspace: Arc::clone(workspace),
        destination,
        focus,
    };
    open_path(input, state, session_registry, events_tx)
        .await
        .map_err(|error| error.message)
}

/// The local body as a test calls it with a path of its own, on `state`'s
/// workspace, windows and events: the path is probed once and opened on
/// what the probe found, `live` handing the tenant's state over for a
/// create. A path that leaves the workspace is refused in the probe's
/// words, with nothing forwarded, and a failure is the sentence the socket
/// reports.
#[cfg(all(test, unix))]
pub(crate) async fn test_open_path(
    state: &Arc<AppState>,
    live: impl FnOnce() -> Option<Arc<AppState>>,
    window_id: &str,
    requested: &Path,
    destination: Option<TabDestination>,
    focus: bool,
    missing: chan_library::MissingPath,
) -> Result<String, String> {
    let (workspace, _) = state
        .workspace
        .snapshot()
        .map_err(|error| error.to_string())?;
    let probe = probe_open(workspace.root(), requested)
        .await
        .map_err(|error| error.to_string())?;
    let resolved = match probe {
        Probe::Inside(resolved) => resolved,
        Probe::Escapes => return Err(WorkspaceRelError::Escape.to_string()),
    };
    let input = OpenInput {
        window_id: window_id.to_owned(),
        resolved,
        missing,
        workspace,
        destination,
        focus,
    };
    open_path(input, live, &state.session_registry, &state.events_tx)
        .await
        .map_err(|error| error.message)
}

/// A host-routed open's acknowledgment and destination.
#[derive(Debug)]
pub(crate) struct RoutedOpen {
    pub(crate) message: String,
    pub(crate) window: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OpenRoutingError {
    #[error("{0}")]
    Refused(String),
    #[error("open task panicked: {0}")]
    ProbeFailed(tokio::task::JoinError),
}

/// What one probe found of a path that stays in the workspace: its name
/// there, or why it has none. Only [`probe_open`] builds one, so the local
/// body ([`open_path`]) runs on a resolution a probe made and on no other.
pub(in crate::path_gate) struct Resolved(Result<String, WorkspaceRelError>);

/// Where one probe found a path to lie.
pub(in crate::path_gate) enum Probe {
    /// In the workspace, or nowhere the probe could say: the workspace's
    /// opener answers it.
    Inside(Resolved),
    /// Outside the workspace's root: the host's to open.
    Escapes,
}

/// Probe on the blocking pool: where `path` lies against the workspace at
/// `workspace_root`. It is a request's one resolution of its path against
/// the tree. A path that stays keeps what the resolution found, a failure
/// other than an escape included, for the workspace's opener.
pub(in crate::path_gate) async fn probe_open(
    workspace_root: &Path,
    path: &Path,
) -> Result<Probe, OpenRoutingError> {
    let root = workspace_root.to_path_buf();
    let requested = path.to_path_buf();
    let probe = tokio::task::spawn_blocking(move || abs_to_workspace_rel(&root, &requested))
        .await
        .map_err(OpenRoutingError::ProbeFailed)?;
    if probe != Err(WorkspaceRelError::Escape) {
        return Ok(Probe::Inside(Resolved(probe)));
    }
    Ok(Probe::Escapes)
}

/// Route a path its probe found outside `tenant`'s workspace through the
/// host that serves the tenant. A hostless tenant refuses with `chan serve
/// PATH` guidance. `missing` reaches the tenant that resolves the path.
pub(in crate::path_gate) async fn forward_open(
    tenant: &TenantWorkspace,
    path: &Path,
    caller_window_id: &str,
    focus: bool,
    missing: chan_library::MissingPath,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<RoutedOpen, OpenRoutingError> {
    forward_through_scope(
        &tenant.scope,
        path,
        caller_window_id,
        focus,
        missing,
        session_registry,
        events_tx,
    )
    .await
}

/// [`forward_open`] through `unserve`, the scope a tenant is served in.
async fn forward_through_scope(
    unserve: &UnserveScope,
    path: &Path,
    caller_window_id: &str,
    focus: bool,
    missing: chan_library::MissingPath,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<RoutedOpen, OpenRoutingError> {
    let host = match unserve {
        UnserveScope::Host(weak) => weak.upgrade(),
        UnserveScope::Standalone { .. } | UnserveScope::Unsupported => None,
    };
    let Some(host) = host else {
        return Err(OpenRoutingError::Refused(escape_guidance(path)));
    };
    match host
        .open_outside_workspace(path, caller_window_id, missing, focus)
        .await
    {
        Ok(ack) => {
            // A browser-origin window without a live page is offered by the
            // page that asked for it: a tab is the browser surface, and only the
            // page knows its own origin (behind a gateway the server does
            // not). Best effort -- the ack already names the window, and the
            // launcher lists it either way.
            if let Some(target) = &ack.open_in_browser {
                let _ = send_window_command_if_live(
                    session_registry,
                    caller_window_id,
                    WindowCommand::OpenWindow {
                        focus,
                        window: ack.window_id.clone(),
                        prefix: target.prefix.clone(),
                        token: target.token.clone(),
                        path: ack.path.clone(),
                    },
                    events_tx,
                );
            }
            Ok(RoutedOpen {
                message: describe_outside_open(&ack),
                window: ack.window_id,
            })
        }
        Err(chan_library::Error::Config(_)) => {
            Err(OpenRoutingError::Refused(escape_guidance(path)))
        }
        Err(error) => Err(OpenRoutingError::Refused(error.to_string())),
    }
}

/// Probe on the blocking pool, then route an escaping path through the host.
/// `None` leaves resolution to the workspace opener, including errors other
/// than an escape. A hostless tenant refuses with `chan serve PATH` guidance.
/// `missing` reaches the tenant that resolves the path.
#[cfg(all(test, unix))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn route_open_if_outside_workspace(
    unserve: &UnserveScope,
    workspace_root: &Path,
    path: &Path,
    caller_window_id: &str,
    focus: bool,
    missing: chan_library::MissingPath,
    session_registry: &SessionRegistry,
    events_tx: &broadcast::Sender<String>,
) -> Result<Option<RoutedOpen>, OpenRoutingError> {
    match probe_open(workspace_root, path).await? {
        Probe::Inside(_) => Ok(None),
        Probe::Escapes => forward_through_scope(
            unserve,
            path,
            caller_window_id,
            focus,
            missing,
            session_registry,
            events_tx,
        )
        .await
        .map(Some),
    }
}

/// The refusal for an escaping path with no surface to route it to.
pub(crate) fn escape_guidance(path: &Path) -> String {
    format!(
        "path escapes workspace root, and this host serves no filesystem to open it in. \
         Run 'chan serve {}' to load it as a workspace window.",
        path.display()
    )
}

/// Why an absolute path could not be expressed relative to a workspace root.
///
/// [`Escape`](Self::Escape) is separated from the rest because it is the one
/// failure that is not a failure: the path is fine, it just belongs to another
/// surface. Workspace Open over HTTP and the control socket routes it there;
/// other resolution failures stay with the workspace opener.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceRelError {
    /// The CLI absolutizes before sending; a relative path is a caller error.
    NotAbsolute,
    /// The path (or its parent, for a name that does not exist yet) is real
    /// and canonical, and sits outside this workspace root.
    Escape,
    /// The path, its parent, or the root itself could not be canonicalized.
    Unresolvable(String),
}

impl std::fmt::Display for WorkspaceRelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAbsolute => formatter.write_str("control path must be absolute"),
            Self::Escape => formatter.write_str("path escapes workspace root"),
            Self::Unresolvable(message) => formatter.write_str(message),
        }
    }
}

/// Where the absolute path `requested` lies under the workspace root
/// `root`, as a `/`-separated name relative to it: the empty name for the
/// root itself. A path that does not exist yet is placed by its parent, so
/// a file to create has a name. Both are canonicalized, so a path reached
/// through a link or `..` is placed where the filesystem holds it.
pub(crate) fn abs_to_workspace_rel(
    root: &Path,
    requested: &Path,
) -> Result<String, WorkspaceRelError> {
    #[cfg(test)]
    count_resolution(root);
    if !requested.is_absolute() {
        return Err(WorkspaceRelError::NotAbsolute);
    }
    let root_canon = root.canonicalize().map_err(|e| {
        WorkspaceRelError::Unresolvable(format!("canonicalize workspace root: {e}"))
    })?;
    // A file that appears while we resolve its parent must still be
    // opened by its own name.
    let exists = requested.exists();
    let existing_or_parent = if exists {
        requested
    } else {
        requested
            .parent()
            .ok_or_else(|| WorkspaceRelError::Unresolvable("path has no parent".to_string()))?
    };
    let canon = existing_or_parent
        .canonicalize()
        .map_err(|e| WorkspaceRelError::Unresolvable(format!("canonicalize path: {e}")))?;
    if !canon.starts_with(&root_canon) {
        return Err(WorkspaceRelError::Escape);
    }
    let candidate =
        if exists {
            canon
        } else {
            canon.join(requested.file_name().ok_or_else(|| {
                WorkspaceRelError::Unresolvable("path has no file name".to_string())
            })?)
        };
    let rel = candidate
        .strip_prefix(&root_canon)
        .map_err(|_| WorkspaceRelError::Escape)?;
    Ok(path_to_posix(rel))
}

/// How many times a path was resolved against each root in this process,
/// by the root as the resolution was handed it.
#[cfg(test)]
static RESOLUTIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::LazyLock::new(Default::default);

/// Count one resolution against `root`.
#[cfg(test)]
fn count_resolution(root: &Path) {
    *RESOLUTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(root.to_path_buf())
        .or_default() += 1;
}

/// How many times a path was resolved against `root` in this process
/// ([`abs_to_workspace_rel`]): what a test reads to count the resolutions
/// of the requests it sent a tenant of that root.
#[cfg(test)]
pub(in crate::path_gate) fn resolutions(root: &Path) -> usize {
    RESOLUTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .copied()
        .unwrap_or(0)
}

fn path_to_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use chan_shell::{ControlRequest, TeamOp};

    use super::*;
    use crate::control_socket::open_tests::{open_state, ready_open_context};
    use crate::control_socket::{test_request, ControlSocketCtx};

    /// The window the commands of these tests name.
    const WINDOW: &str = "w-read";

    /// How long a [`HeldCell`] keeps the write guard when nobody lets it go.
    /// A command that waits for the cell on the runtime's only worker parks
    /// the test itself, so the hold has to end on its own for such a run to
    /// end red and not hung.
    const HELD_AT_MOST: Duration = Duration::from_secs(2);

    /// How long unrelated async work, and then a command's answer, are given
    /// beside a held cell: well past any scheduling delay, and well inside
    /// [`HELD_AT_MOST`], so a parked worker cannot meet it.
    const PROGRESS_WITHIN: Duration = Duration::from_secs(1);

    /// A socket context over `state`'s windows, events and buses, with the
    /// state installed as the tenant's and the adapter the tenant's builder
    /// makes of the state's own tenant.
    fn context(state: &Arc<AppState>) -> ControlSocketCtx {
        let mut ctx = ready_open_context(state);
        ctx.adapter = crate::path_gate::host::control_adapter(&state.workspace);
        ctx
    }

    /// The eight commands that read the workspace, each as a request that
    /// passes every check its arm makes before it needs the workspace, on a
    /// tenant whose window [`WINDOW`] is connected.
    fn reading_requests(root: &Path) -> Vec<(&'static str, ControlRequest)> {
        vec![
            (
                "open of a graph link",
                ControlRequest::OpenGraphLink {
                    window_id: WINDOW.into(),
                    link: "chan://graph?m=s".into(),
                    focus: false,
                    destination: None,
                },
            ),
            (
                "graph",
                ControlRequest::OpenGraph {
                    window_id: WINDOW.into(),
                    focus: false,
                    path: None,
                    destination: None,
                },
            ),
            (
                "terminal new",
                ControlRequest::OpenTermNew {
                    window_id: WINDOW.into(),
                    focus: false,
                    path: None,
                    tab_name: None,
                    tab_group: None,
                    command: None,
                    env: BTreeMap::new(),
                    destination: None,
                },
            ),
            (
                "upload",
                ControlRequest::Upload {
                    window_id: WINDOW.into(),
                    path: root.to_path_buf(),
                },
            ),
            (
                "download",
                ControlRequest::Download {
                    window_id: WINDOW.into(),
                    path: root.to_path_buf(),
                },
            ),
            (
                "search",
                ControlRequest::WorkspaceSearch {
                    request: chan_workspace::WorkspaceSearchRequest {
                        query: Some("needle".into()),
                        domains: vec![chan_workspace::WorkspaceSearchDomain::Content],
                        ..Default::default()
                    },
                },
            ),
            ("team load", team_load("squad")),
            ("window new", ControlRequest::WindowNew { focus: false }),
        ]
    }

    /// `cs terminal team load` of the team saved at `dir`, from no window.
    fn team_load(dir: &str) -> ControlRequest {
        ControlRequest::TerminalTeam {
            focus: false,
            dir: dir.into(),
            op: TeamOp::Load,
            config_toml: None,
            brief_content: None,
            script: false,
            window_id: None,
            destination: None,
            tabs: false,
        }
    }

    /// What a command answered, as these tests compare it.
    fn told(response: ControlResponse) -> String {
        match response {
            ControlResponse::Ok { message } => format!("ok: {message}"),
            ControlResponse::Error { message } => format!("error: {message}"),
            other => format!("{other:?}"),
        }
    }

    /// The sentence the HTTP handlers answer for `error`.
    async fn http_sentence(error: &StateAccessError) -> String {
        let response = crate::error::err_state(error);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the refusal's body");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("the refusal's json");
        body["error"]
            .as_str()
            .expect("the refusal's sentence")
            .to_owned()
    }

    /// The cell of an adapter's tenant, its write guard held on another
    /// thread as a storage reset or a metadata import holds it.
    struct HeldCell {
        release: std::sync::mpsc::Sender<()>,
        writer: std::thread::JoinHandle<()>,
    }

    impl HeldCell {
        fn hold(adapter: &ControlAdapter) -> Self {
            let cell = Arc::clone(&adapter.tenant.cell);
            let (ready, held) = std::sync::mpsc::sync_channel(0);
            let (release, released) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                let _guard = cell.blocking_write();
                ready.send(()).expect("signal the held write guard");
                let _ = released.recv_timeout(HELD_AT_MOST);
            });
            held.recv().expect("the writer holds the tenant's cell");
            Self { release, writer }
        }

        fn let_go(self) {
            let _ = self.release.send(());
            self.writer.join().expect("the cell's writer");
        }
    }

    /// A task that reports once a short timer of its own has fired, which
    /// it cannot do while the runtime's only worker is parked.
    fn unrelated_progress() -> tokio::sync::oneshot::Receiver<()> {
        let (fired, progress) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = fired.send(());
        });
        progress
    }

    /// While a storage reset or a metadata import holds the tenant's cell,
    /// each command that reads the workspace answers at once the sentence
    /// the HTTP handlers answer, and keeps no runtime worker waiting: the
    /// command is scheduled first on the runtime's only worker, where a wait
    /// for the cell would park the timer behind it.
    #[tokio::test(flavor = "current_thread")]
    async fn every_reading_command_beside_a_held_cell_answers_busy_at_once() {
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let busy = http_sentence(&StateAccessError::Busy).await;
        assert_eq!(
            busy, "workspace busy: workspace state is temporarily unavailable; retry in a moment",
            "the HTTP handlers' busy sentence"
        );

        let mut answers = Vec::new();
        for (name, request) in reading_requests(root.path()) {
            let held = HeldCell::hold(&ctx.adapter);
            let answer = tokio::spawn({
                let ctx = ctx.clone();
                async move { test_request(request, &ctx).await }
            });
            let progress = tokio::time::timeout(PROGRESS_WITHIN, unrelated_progress()).await;
            let answer = tokio::time::timeout(PROGRESS_WITHIN, answer).await;
            held.let_go();
            assert!(
                matches!(progress, Ok(Ok(()))),
                "{name}: a wait for the tenant's cell starved unrelated async progress"
            );
            let answer = answer
                .unwrap_or_else(|_| panic!("{name} did not answer beside a held cell"))
                .expect("the command's task");
            answers.push((name, told(answer)));
        }
        let expected: Vec<_> = reading_requests(root.path())
            .into_iter()
            .map(|(name, _)| (name, format!("error: {busy}")))
            .collect();
        assert_eq!(answers, expected);
    }

    /// A command that needs the workspace beside an empty cell says which
    /// empty cell it met: one the tenant owes a workspace is being
    /// reopened, in the sentence the HTTP handlers answer, and one it owes
    /// none is missing. The eight reading commands and the open of a path
    /// answer alike.
    #[tokio::test]
    async fn a_command_beside_an_empty_cell_says_whether_a_reopen_is_owed() {
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let requests = || {
            let mut requests = reading_requests(root.path());
            requests.push((
                "open of a path",
                ControlRequest::OpenPath {
                    window_id: WINDOW.into(),
                    path: root.path().join("note.md"),
                    focus: false,
                    destination: None,
                },
            ));
            requests
        };
        let reopening = http_sentence(&StateAccessError::Reopening).await;
        assert_eq!(
            reopening,
            "workspace is being reopened: a reset or an import could not reopen it, and it is \
             asked for again; retry in a moment",
            "the HTTP handlers' reopening sentence"
        );
        let emptied = ctx
            .adapter
            .tenant
            .cell
            .try_write()
            .expect("a free cell")
            .take();
        assert!(emptied.is_some(), "fixture: the cell held a workspace");

        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (owed, sentence) in [
            (true, reopening.as_str()),
            (false, "workspace cell unavailable"),
        ] {
            ctx.adapter.tenant.reopen_owed.store(owed, Ordering::SeqCst);
            for (name, request) in requests() {
                answers.push((owed, name, told(test_request(request, &ctx).await)));
                expected.push((owed, name, format!("error: {sentence}")));
            }
        }
        assert_eq!(
            answers, expected,
            "(whether a reopen is owed, the command, its answer)"
        );
        assert!(
            !root.path().join("note.md").exists(),
            "an open beside an empty cell made nothing"
        );
    }

    /// A team of one agent member whose terminal, once it has said that it
    /// takes bracketed paste as an agent's interface does, copies what it is
    /// sent to `capture` byte for byte: raw mode comes first, so the
    /// terminal hands the input over as it was written.
    #[cfg(unix)]
    fn capturing_team(capture: &Path) -> chan_workspace::TeamConfig {
        let mut config: chan_workspace::TeamConfig = toml::from_str(
            r#"
team_name = "prompt-probe"
host_name = "Neo"
host_handle = "@@Neo"
tab_group = "prompt-probe"
created_at = "2026-05-29T00:00:00Z"

[[members]]
handle = "@@Lead"
command = ""
is_lead = true
env = { CHAN_AGENT = "codex" }
"#,
        )
        .expect("a valid team");
        config.members[0].command = format!(
            "stty raw -echo; printf '\\033[?2004h'; cat > '{}'",
            capture.display()
        );
        config
    }

    /// `cs terminal team load` pokes an agent with the identity prompt the
    /// workspace's own root renders, byte for byte, though the root reaches
    /// the prompt as the view's display string: the prompt prints the root
    /// and nothing opens it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_loaded_teams_identity_poke_is_the_prompt_of_the_workspaces_root() {
        use crate::routes::team_config::identity_prompt;

        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        assert!(
            ctx.terminal_registry
                .set(Arc::clone(&state.terminal_sessions))
                .is_ok(),
            "a fresh registry cell"
        );
        let scratch = tempfile::tempdir().expect("a directory for the capture");
        let capture = scratch.path().join("poke");
        let config = capturing_team(&capture);
        std::fs::create_dir_all(root.path().join("squad")).expect("the team's directory");
        std::fs::write(
            root.path().join("squad/config.toml"),
            toml::to_string(&config).expect("the team's toml"),
        )
        .expect("the team's config");

        // The prompt as the workspace's own root renders it, and the writes
        // that deliver it to the member's agent.
        let workspace_root = ctx
            .adapter
            .tenant
            .cell
            .try_read()
            .expect("a free cell")
            .as_ref()
            .expect("a filled cell")
            .workspace
            .root()
            .to_path_buf();
        let lead = &config.members[0];
        let prompt = identity_prompt(&config, &workspace_root, "squad", lead);
        let agent = chan_shell::SubmitAgent::derive(
            &lead.command,
            lead.env.get("CHAN_AGENT").map(String::as_str),
        );
        let expected = chan_shell::submit_writes(prompt.clone(), agent)
            .concat()
            .into_bytes();

        let response = test_request(team_load("squad"), &ctx).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let captured = loop {
            let bytes = std::fs::read(&capture).unwrap_or_default();
            if bytes.len() >= expected.len() || std::time::Instant::now() >= deadline {
                break bytes;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        state.terminal_sessions.close_matching(Some("@@Lead"), None);

        assert!(
            matches!(
                &response,
                ControlResponse::Ok { message } if message.contains("poked 1 agent(s)")
            ),
            "{response:?}"
        );
        let bootstrap = workspace_root.join("squad").join("bootstrap.md");
        assert!(
            prompt.contains(&format!(
                "Read the team process at {},",
                bootstrap.display()
            )) && prompt.contains(&format!("resolve against {}.", workspace_root.display())),
            "fixture: the prompt names the bootstrap and the root: {prompt:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&captured),
            String::from_utf8_lossy(&expected),
            "the poke the member's terminal was sent"
        );
        assert_eq!(captured, expected, "the poke's bytes");
    }

    /// The identity prompt prints the root and opens nothing, so a root's
    /// display string renders the prompt the root itself renders, bytes
    /// that are not Unicode included: a lossy conversion replaces them the
    /// same way before a path separator as before the end.
    #[cfg(unix)]
    #[test]
    fn an_identity_prompt_of_a_roots_display_string_is_the_prompt_of_the_root() {
        use std::os::unix::ffi::OsStrExt;

        use crate::routes::team_config::identity_prompt;

        let config = capturing_team(Path::new("/unused"));
        let lead = &config.members[0];
        // A byte that is no Unicode inside a component, and a sequence cut
        // short at the root's end, where the team's directory is joined.
        let root = Path::new(std::ffi::OsStr::from_bytes(b"/srv/w\xffs/team-\xe2\x82"));
        let display = root.to_string_lossy().into_owned();
        assert_ne!(
            display.as_bytes(),
            root.as_os_str().as_bytes(),
            "fixture: the conversion loses bytes"
        );
        assert_eq!(
            identity_prompt(&config, Path::new(&display), "squad/a", lead),
            identity_prompt(&config, root, "squad/a", lead),
        );
    }
}

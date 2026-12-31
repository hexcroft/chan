//! The control socket's way to its tenant's workspace and scope, and the
//! open of a path that the socket and `POST /api/open` share.
//!
//! The socket's context holds a [`ControlAdapter`] and nothing else of the
//! tenant. A command that needs the workspace reaches it as a
//! [`WorkspaceCommand`], from the point where it first needs it, through
//! [`dispatch_workspace`]. For a command that reads the workspace, for the
//! open of a path and for the write of a team, the dispatch looks at the
//! tenant's cell once and without waiting: a reading command runs on that
//! view, the open in the workspace it pins, and a team's write takes from
//! it the root's spelling and the generation of its admit. A window close's
//! delete of a layout its window left behind is handed no view: its
//! operation reads the cell itself, as the team write's does. What the
//! socket may do with the scope the tenant is served in, it does through
//! the adapter's projections: the process's identity, the close of what
//! the process serves and the host's windows and tunnels.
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
//!
//! # A command that writes
//!
//! The local body of an open runs on an admit of the open's typed
//! operation, whichever source asked for it, a window close deletes a
//! layout its window left behind through the session delete's, and
//! `cs terminal team new` writes its team through the team write's, the
//! operation the write route runs. The socket's dispatch mints each admit
//! once a command has reached its body, from a [`Dispatched`], which only
//! [`ControlAdapter`] builds: an open's and a team write's in the
//! generation the dispatch read with the workspace, and a delete's in the
//! generation the gate is in when the close comes to it. An open that is
//! forwarded never reaches the body and holds no admit, and neither does a
//! close that removed a window, nor a team command answered ahead of its
//! write, by one of its checks or with a script.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use axum::response::{IntoResponse, Response};
use chan_library::UnserveScope;
use chan_shell::{ControlResponse, Identity, ServeKind, TabDestination};
use chan_workspace::Workspace;
use tokio::sync::broadcast;

use super::http::sessions::{SessionRefused, StaleLayout};
use super::http::Nonce;
use super::op::{
    Admit, Admitted, ControlCommand, ControlOp, OpRefused, OpenPath, SessionDelete, WriteTeamConfig,
};
use super::read::WorkspaceReadView;
#[cfg(test)]
use super::witness::DispatchRecord;
use super::{PathGate, TenantWorkspace};
use crate::control_socket::{
    describe_outside_open, parent_rel, queue_open, read_command, require_connected_window,
    send_window_command_if_live, team_new, ControlDeps, OpenTarget, ReadCommand, TeamSpawnPlan,
    WindowCommand,
};
use crate::routes::sessions::SessionQuery;
use crate::routes::team_config::TeamWrite;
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

    /// The token of the one admit of `command`, in `generation`: the
    /// generation the dispatch read for the command. The dispatch asks for
    /// it where a command has reached its body, so a command answered ahead
    /// of its body draws no nonce and is minted no admit.
    ///
    /// The command is the dispatch's to name, and [`Admit::verify`] holds
    /// the admit to it: one minted under a command whose operation is not
    /// the admit's is refused by the operation it reaches.
    fn dispatched(&self, command: ControlCommand, generation: u64) -> Dispatched {
        let nonce = Nonce::draw();
        #[cfg(test)]
        self.tenant.gate.test_witness().dispatch(DispatchRecord {
            command,
            nonce,
            generation,
        });
        Dispatched {
            command,
            nonce,
            gate: Arc::downgrade(&self.tenant.gate),
            generation,
            _built_here: (),
        }
    }
}

/// A command of the control socket that writes, dispatched as far as its
/// body: the command, the nonce drawn for it, and the gate and the
/// generation its admit is minted in. A control admit is made from one and
/// from nothing else ([`Admit::from_dispatch`]). Only
/// [`ControlAdapter::dispatched`] builds one, its last field being private
/// to this module, so a tenant's workspace alone mints no control admit.
pub(in crate::path_gate) struct Dispatched {
    pub(in crate::path_gate) command: ControlCommand,
    /// The nonce the records of the command's operation carry.
    pub(in crate::path_gate) nonce: Nonce,
    /// The gate of the tenant the command was dispatched on.
    pub(in crate::path_gate) gate: Weak<PathGate>,
    /// The generation the dispatch read for the command.
    pub(in crate::path_gate) generation: u64,
    _built_here: (),
}

impl<O: ControlOp> Admit<O> {
    /// Whether this admit is one that `adapter`'s dispatch minted for a
    /// command whose operation is `O`, asked by a command body that acts
    /// ahead of its operation, before it acts: the source, the command and
    /// the gate, as [`Admit::verify`] judges them, with the admit kept for
    /// the operation. Nothing of the tenant but its gate is read, so a body
    /// that then waits on a window holds no cell and pins no workspace. Any
    /// other admit is [`OpRefused::Identity`], with nothing applied.
    pub(crate) fn check_control_for(&self, adapter: &ControlAdapter) -> Result<(), OpRefused> {
        self.check_control_on(&adapter.tenant)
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
    /// holds a cell of its own ([`super::TestCell`]): an open gate,
    /// registries of its own, no host, the root of the workspace the cell
    /// holds now (none for an empty or a held cell), and a library that
    /// lists no workspace, opened over a registry file that does not exist
    /// and is never written.
    pub(crate) fn test_over_cell(cell: super::TestCell) -> Self {
        let cell = cell.0;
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
    pub(crate) fn test_cell(&self) -> super::TestCell {
        self.tenant.test_cell()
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
    /// The delete of the saved layout a window that is gone left behind,
    /// which a window close comes to once it has found no window to
    /// remove: `key` names the layout in the workspace's session store, and
    /// `id` the window as the command named it, which the answer repeats.
    StaleLayout { id: String, key: String },
    /// `cs terminal team new` of a config that is parsed and judged, from
    /// its write on: `write` is the checked write and `window` the window
    /// that asked for it, the two the write's admit binds, and `spawn` is
    /// how the team comes up once it is written.
    TeamNew {
        write: TeamWrite,
        window: Option<String>,
        spawn: Box<TeamSpawnPlan>,
    },
}

/// Run `command` on the workspace of the tenant whose adapter `deps`
/// carries: the one entry of every command of the control socket that
/// needs it. The view a command is given and the admit it is minted come
/// from that adapter, and the windows, events and state its body reads
/// from the same context, so a command's view and its body are of one
/// tenant.
///
/// A command that reads, and the open, are given one view of the tenant's
/// cell, taken without waiting. A cell that has no view to give is the
/// command's answer ([`cell_refusal`]) before anything of the command runs.
/// A reading command is handed the view, to let go of when it has read
/// what it needs; the open keeps it for its own length.
///
/// The delete of a stale layout is given no view. It is minted its admit
/// here, in the generation the gate is in now, which is when the window
/// close came to the delete and not when the close arrived, and its
/// operation judges the gate and reads the cell itself
/// ([`TenantWorkspace::op_session_delete_for_control`]).
///
/// A team's write is given a view for what it reads ahead of its
/// operation: the root's spelling, which the team's identity pokes print,
/// and the generation its admit is minted in. A cell with no view to give
/// is its answer too. The view is let go before the body runs
/// ([`team_new`]): the body waits on a window's reply and on the team's
/// terminals, and its operation reads the cell itself
/// ([`TenantWorkspace::op_write_team_config`]), so the team is written in
/// the workspace the cell holds then.
pub(crate) async fn dispatch_workspace(
    deps: ControlDeps<'_>,
    command: WorkspaceCommand,
) -> ControlResponse {
    let adapter = deps.adapter;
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
        WorkspaceCommand::StaleLayout { id, key } => {
            let tenant = &adapter.tenant;
            let dispatched =
                adapter.dispatched(ControlCommand::WindowClose, tenant.gate.generation());
            let admit =
                Admit::<SessionDelete>::from_dispatch(dispatched, SessionQuery::for_window(key));
            stale_layout_answer(&id, tenant.op_session_delete_for_control(admit).await)
        }
        WorkspaceCommand::TeamNew {
            write,
            window,
            spawn,
        } => {
            let view = match adapter.tenant.read_view() {
                Ok(view) => view,
                Err(error) => return cell_refusal(error),
            };
            let (_, generation) = view.pinned_in();
            let root = view.root_display();
            // The body waits on a window's reply and on the team's
            // terminals, and its write reads the cell itself: the view pins
            // the workspace across neither.
            drop(view);
            let admit = Admit::<WriteTeamConfig>::from_dispatch(
                adapter.dispatched(ControlCommand::TeamNew, generation),
                (write, window),
            );
            team_new(admit, root, *spawn, deps).await
        }
    }
}

/// What a window close answers for the delete of the layout its window
/// left behind. A layout that was there is deleted. A delete that could
/// not look for one answers the sentence the HTTP handlers answer a held
/// cell ([`WORKSPACE_BUSY`](crate::error::WORKSPACE_BUSY)): the cell is
/// held, or the gate is closed or has left the generation the admit was
/// minted in. A store that holds no such layout, and a cell that holds no
/// workspace, answer that nothing by the window's id exists.
fn stale_layout_answer(id: &str, ended: Result<StaleLayout, SessionRefused>) -> ControlResponse {
    match ended {
        Ok(StaleLayout::Deleted) => ControlResponse::Ok {
            message: format!("deleted saved layout for {id} (no live window)"),
        },
        // A delete that could not look does not know whether the window
        // left a saved layout. With no window closed either, that is not an
        // answer that nothing by this id exists.
        Err(SessionRefused::Op(OpRefused::Busy | OpRefused::State(StateAccessError::Busy))) => {
            ControlResponse::Error {
                message: crate::error::WORKSPACE_BUSY.to_string(),
            }
        }
        Ok(StaleLayout::Absent)
        | Err(SessionRefused::Op(OpRefused::State(
            StateAccessError::Missing | StateAccessError::Reopening,
        ))) => ControlResponse::Error {
            message: format!("no window or saved layout for {id}"),
        },
        Err(SessionRefused::Failed(error)) => ControlResponse::Error {
            message: format!("cannot delete saved layout for {id}: {error}"),
        },
        Err(SessionRefused::Unreturned(failed)) => ControlResponse::Error {
            message: failed.words(),
        },
        Err(SessionRefused::Op(OpRefused::Identity)) => ControlResponse::Error {
            message: "operation identity mismatch".to_owned(),
        },
    }
}

/// What a command answers where the tenant's cell has no view to give: the
/// sentence the HTTP handlers answer
/// ([`WORKSPACE_BUSY`](crate::error::WORKSPACE_BUSY)) for a held cell, and
/// what is wrong with the cell otherwise.
pub(crate) fn cell_refusal(error: StateAccessError) -> ControlResponse {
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
            crate::path_gate::http::files::editors_frozen_response("create"),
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
/// caller wants created needs a live tenant and a path admission, which is
/// made in the generation `expected` the open's admit was minted in: a gate
/// that left it refuses the create.
///
/// It runs on what the request's one probe found of the path
/// ([`Resolved`]) and never asks the tree where the path lies: the name the
/// probe found is the name it stats, opens and creates, and a path the
/// probe could not name is refused in the probe's words.
///
/// `tenant` is the tenant the open's admit was verified against. Only a
/// create takes the tenant's state, once the open reaches it, and the
/// state is held there to be `tenant`'s own before anything is admitted:
/// another tenant's state is refused in the sentence of an invariant
/// broken, with nothing created, admitted or queued.
pub(in crate::path_gate) async fn open_path(
    tenant: &TenantWorkspace,
    input: OpenInput,
    state: impl FnOnce() -> Option<Arc<AppState>>,
    session_registry: &Arc<SessionRegistry>,
    events_tx: &broadcast::Sender<String>,
    expected: u64,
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
            if !tenant.owns_state(&state) {
                let op = crate::route_authority::OpId::OpenPath;
                tracing::error!(
                    op = ?op,
                    class = ?op.class(),
                    window = %window_id,
                    path = %rel,
                    "admit refused: the state is another tenant's"
                );
                return Err(OpenError::from(OpRefused::Identity));
            }
            let session_registry = Arc::clone(session_registry);
            let events_tx = events_tx.clone();
            // Once we start creating a file, a disconnect must not leave
            // the command that opens it behind.
            crate::routes::run_to_end("open", async move {
                let target = create_for_open(&state, workspace, rel, &window_id, expected).await?;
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
    expected: u64,
) -> Result<OpenTarget, OpenError> {
    use crate::path_gate::doc_sessions::Destination;
    use crate::path_gate::Refused;
    use chan_workspace::ChanError;

    let admitted =
        crate::path_gate::http::files::admit_create(state, &workspace, &rel, expected).await;
    let (paths, folders) = match admitted {
        Ok(admitted) => admitted,
        Err(response) => return Err(OpenError::admission(response).await),
    };
    if crate::path_gate::http::files::editors_closing(state) {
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
        .workspace
        .prepare_destination(&rel, &workspace, &paths.lease)
        .await
    {
        Err(Refused::Failed(ChanError::PathAlreadyExists(_))) => {}
        Err(Refused::Failed(error)) => return Err(OpenError::create(&rel, error)),
        Err(refused) => {
            return Err(
                OpenError::admission(super::http::files::destination_refusal(refused)).await,
            )
        }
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
                    if crate::path_gate::http::files::editors_closing(&state) {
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
/// the probe's own resolution of it, by the local body, on the one admit
/// minted here for it: once the asking window is known to be connected, in
/// the generation the view read with its workspace. A path that is
/// forwarded, and an open refused ahead of the body, are minted none.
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
    let (_, generation) = view.pinned_in();
    let admit = Admit::<OpenPath>::from_dispatch(
        adapter.dispatched(ControlCommand::Open, generation),
        input,
    );
    open_admitted(&adapter.tenant, admit, state, session_registry, events_tx).await
}

/// The local body of an open, for a command of the control socket: the
/// socket's side of what [`TenantWorkspace::op_open_path`] is to a route.
/// `admit` is checked first, as `tenant`'s own for the open and as one the
/// socket's dispatch minted, and the body then runs on what the admit
/// binds, `state` handing the tenant's state over for a create.
///
/// An admit that is another tenant's, minted under another command's name
/// or minted by a route is refused in the sentence a route answers such an
/// admit, with nothing queued and nothing made.
async fn open_admitted(
    tenant: &TenantWorkspace,
    admit: Admit<OpenPath>,
    state: impl FnOnce() -> Option<Arc<AppState>>,
    session_registry: &Arc<SessionRegistry>,
    events_tx: &broadcast::Sender<String>,
) -> Result<String, String> {
    let admitted = admit
        .verify(tenant)
        .and_then(Admitted::from_control)
        .map_err(|refused| OpenError::from(refused).message)?;
    let expected = admitted.expected;
    open_path(
        tenant,
        admitted.input,
        state,
        session_registry,
        events_tx,
        expected,
    )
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
    let expected = state.workspace.gate.test_generation();
    open_path(
        &state.workspace,
        input,
        live,
        &state.session_registry,
        &state.events_tx,
        expected,
    )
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
pub(in crate::path_gate) fn abs_to_workspace_rel(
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
    use std::sync::Mutex;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use chan_shell::{ControlRequest, TeamOp};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::control_socket::open_tests::{open_state, ready_open_context};
    use crate::control_socket::{test_request, ControlSocketCtx};
    use crate::path_gate::endpoint::{DeleteSession, PostOpen};
    use crate::path_gate::http::open::OpenArms;
    use crate::path_gate::http::sessions::{ByTenant, SessionEnd, SessionRefused};
    use crate::path_gate::http::Assembly;
    use crate::path_gate::witness::{AdmissionRecord, Effect, EffectRecord, Step};
    use crate::path_gate::{top_level, Op, Row};
    use crate::route_authority::{OpId, TenantTable};
    use crate::routes::open::OpenRequest;

    /// The window the commands of these tests name.
    const WINDOW: &str = "w-read";

    /// How long a [`HeldCell`] keeps the write guard when nobody lets it go.
    /// A command that blocks on the cell parks the runtime's only worker,
    /// and the test with it, so the hold has to end on its own for such a
    /// run to end red and not hung.
    const HELD_AT_MOST: Duration = Duration::from_secs(2);

    /// How long unrelated async work, and then a command's answer, are given
    /// beside a held cell: well past any scheduling delay, and well inside
    /// [`HELD_AT_MOST`], so neither a parked worker nor an async wait for
    /// the cell can meet it.
    const PROGRESS_WITHIN: Duration = Duration::from_secs(1);

    /// A socket context over `state`'s windows, events and buses, with the
    /// state installed as the tenant's and the adapter the tenant's builder
    /// makes of the state's own tenant.
    fn context(state: &Arc<AppState>) -> ControlSocketCtx {
        let mut ctx = ready_open_context(state);
        ctx.adapter = ControlAdapter::new(state.workspace.clone());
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

    // Opening VNC only sends a window command. It also works in a
    // standalone terminal, which has no workspace to read.
    #[tokio::test]
    async fn open_vnc_queues_a_window_command_beside_a_held_or_empty_cell() {
        let (_cfg, _root, state) = open_state();
        let ctx = context(&state);
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let mut check_open = async || {
            let request = ControlRequest::OpenVnc {
                window_id: WINDOW.into(),
                target: chan_shell::parse_vnc_uri("vnc://localhost").unwrap(),
                focus: false,
                destination: None,
            };
            let reply = tokio::time::timeout(PROGRESS_WITHIN, test_request(request, &ctx))
                .await
                .expect("the command does not wait for the workspace");
            assert_eq!(told(reply), "ok: vnc request queued for localhost:5900");
            let frames = window_commands(&mut events);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["command"], "open_vnc");
            assert_eq!(frames[0]["focus"], false);
        };

        let held = HeldCell::hold(&ctx.adapter);
        check_open().await;
        held.let_go();
        let _workspace = ctx
            .adapter
            .tenant
            .cell
            .try_write()
            .expect("a free cell")
            .take()
            .expect("the fixture holds a workspace");
        check_open().await;
    }

    /// While a storage reset or a metadata import holds the tenant's cell,
    /// each command that reads the workspace answers at once the sentence
    /// the HTTP handlers answer, and keeps no runtime worker waiting. The
    /// command is scheduled first on the runtime's only worker: a blocking
    /// wait for the cell parks the unrelated progress's timer behind it, or
    /// answers once the hold ends by itself, not busy; an async wait parks
    /// nothing, and the bound on the answer catches it.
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
                "{name}: a blocking wait for the tenant's cell starved unrelated async progress"
            );
            let answer = answer
                .unwrap_or_else(|_| {
                    panic!("{name} did not answer beside a held cell: an async wait for the cell")
                })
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
    /// none is missing. The eight reading commands, the open of a path and
    /// the write of a team answer alike, and a command the cell refuses is
    /// minted no admit.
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
            requests.push(("write of a team", team_new_of(TEAM, None, false)));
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
            !root.path().join("note.md").exists() && !root.path().join("teams").exists(),
            "an open and a team's write beside an empty cell made nothing"
        );
        assert_eq!(
            ctx.adapter.tenant.gate.test_witness().dispatches(),
            [],
            "and neither was minted an admit"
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

    /// The path of the row that opens a path over HTTP.
    const OPEN: &str = "/api/open";

    /// `cs open` of `path` from the tests' window.
    fn open_of(path: PathBuf) -> ControlRequest {
        ControlRequest::OpenPath {
            window_id: WINDOW.into(),
            path,
            focus: false,
            destination: None,
        }
    }

    /// The root the workspace of `adapter`'s tenant resolves paths against:
    /// what its resolutions are counted under.
    fn pinned_root(adapter: &ControlAdapter) -> PathBuf {
        let view = adapter.tenant.read_view().expect("a live workspace");
        view.pinned_in().0.root().to_path_buf()
    }

    /// The window commands queued on `events` so far, oldest first.
    fn window_commands(events: &mut broadcast::Receiver<String>) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            match events.try_recv() {
                Ok(frame) => {
                    let frame: Value = serde_json::from_str(&frame).expect("a JSON frame");
                    if frame["type"] == "window_command" {
                        frames.push(frame);
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => return frames,
                Err(error) => panic!("lost event evidence: {error}"),
            }
        }
    }

    /// The command that queues the file `path` for the tests' window.
    fn open_file(path: &str) -> Value {
        json!({
            "type": "window_command", "window_id": WINDOW, "command": "open_file",
            "focus": false, "path": path,
        })
    }

    /// The names in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("a readable folder")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// One create of `path` in the workspace's root: the path's key, and
    /// the root's, the folder the file is made in, held beside it.
    fn create_of(path: &str, generation: u64) -> AdmissionRecord {
        AdmissionRecord {
            op: Op::Create,
            keys: vec![String::new(), path.to_owned()],
            generation,
        }
    }

    /// The status of an HTTP answer and its JSON body.
    async fn http_answer(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        (
            status,
            serde_json::from_slice(&body).expect("a JSON answer"),
        )
    }

    /// What a route answers an admit that is not its tenant's own for its
    /// operation and its source.
    fn identity_mismatch() -> (StatusCode, Value) {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "operation identity mismatch"}),
        )
    }

    /// The local body on `admit`, as the socket's open of `state`'s tenant
    /// runs it: on the tenant's windows and events, with the state at hand
    /// for a create.
    async fn open_on(
        adapter: &ControlAdapter,
        state: &Arc<AppState>,
        admit: Admit<OpenPath>,
    ) -> Result<String, String> {
        top_level(open_admitted(
            &adapter.tenant,
            admit,
            || Some(Arc::clone(state)),
            &state.session_registry,
            &state.events_tx,
        ))
        .await
    }

    /// The admit `adapter`'s dispatch mints under `command` for an open of
    /// `path` from the tests' window, made as [`open_for_control`] makes
    /// its own: the path probed once against the workspace of one view, and
    /// the token drawn in that view's generation.
    async fn control_open_admit(
        adapter: &ControlAdapter,
        command: ControlCommand,
        path: &Path,
    ) -> Admit<OpenPath> {
        let view = adapter.tenant.read_view().expect("a live workspace");
        let (workspace, generation) = view.pinned_in();
        let Ok(Probe::Inside(resolved)) = probe_open(workspace.root(), path).await else {
            panic!("fixture: a path in the workspace");
        };
        let input = OpenInput {
            window_id: WINDOW.to_owned(),
            resolved,
            missing: chan_library::MissingPath::Create,
            workspace: Arc::clone(workspace),
            destination: None,
            focus: false,
        };
        Admit::from_dispatch(adapter.dispatched(command, generation), input)
    }

    /// One request for `uri` to `router`, a route of `state`'s own that a
    /// capture handler answers.
    async fn sent(
        state: &Arc<AppState>,
        router: axum::Router<Arc<AppState>>,
        method: &str,
        uri: &str,
    ) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request");
        let response = router
            .with_state(Arc::clone(state))
            .oneshot(request)
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// The admit of an open of `path` from the tests' window that a real
    /// `POST /api/open` to `state`'s own row yields: the row is minted by
    /// its mint and taken by its extractor, in a handler registered at the
    /// row through a real assembly, which hands the row out in place of
    /// consuming it, and the row's own resolver then binds the admit.
    async fn route_open_admit(state: &Arc<AppState>, path: &Path) -> Admit<OpenPath> {
        let (handed, row) = tokio::sync::oneshot::channel();
        let handed = Arc::new(Mutex::new(Some(handed)));
        let capture = move |row: Row<PostOpen>| {
            let handed = Arc::clone(&handed);
            async move {
                let handed = handed.lock().unwrap().take().expect("one request");
                let _ = handed.send(row);
            }
        };
        let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
        sent(state, assembly.post(OPEN, capture), "POST", OPEN).await;
        let row = row.await.expect("the handler took the row");
        let request = OpenRequest {
            window_id: WINDOW.into(),
            target: path.to_str().expect("a path that is Unicode").to_owned(),
            must_exist: false,
        };
        match row.resolve(request).await {
            OpenArms::Workspace(admit) => admit,
            _ => panic!("a path in the workspace takes the Workspace arm"),
        }
    }

    #[tokio::test]
    async fn an_open_refuses_a_dirty_drawing_at_a_free_name() {
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let path = "board.excalidraw";
        let canvas = crate::path_gate::http::files::dirty_drawing_at_free_name(&state, path).await;
        let response = test_request(open_of(root.path().join(path)), &ctx).await;
        assert_eq!(
            told(response),
            "error: create board.excalidraw: io error: document removal is unsettled"
        );
        assert_eq!(
            canvas.session().http_write_view().conflict_mtime_ns,
            Some(None)
        );
        assert!(!root.path().join(path).exists());
        assert!(!state.self_writes.should_suppress(path));
        assert!(window_commands(&mut events).is_empty());
    }

    /// `cs open` of a file that is missing reaches the local body on one
    /// admit, minted for the open in the generation the dispatch read with
    /// the workspace, and makes the file under one admission of the gate: a
    /// create of the file's path with the root's key held beside it. The
    /// file is queued for the asking window, and the path was resolved
    /// against the tree once.
    #[tokio::test]
    async fn an_open_of_a_missing_file_is_minted_one_admit_and_makes_it_under_one_create() {
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let tree = pinned_root(&ctx.adapter);
        let before = names_in(root.path());
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let log = gate.test_witness();
        assert_eq!(resolutions(&tree), 0, "fixture: nothing resolved yet");

        let response = test_request(open_of(root.path().join("fresh.md")), &ctx).await;
        assert_eq!(told(response), "ok: open request queued for fresh.md");
        let dispatches = log.dispatches();
        let [minted] = dispatches.as_slice() else {
            panic!("the open is minted one admit, not {dispatches:?}");
        };
        assert_eq!(
            (minted.command, minted.generation),
            (ControlCommand::Open, generation),
            "the admit is the open's, in the generation of the dispatch's view"
        );
        assert_eq!(
            log.admission_origins(),
            [(
                crate::path_gate::witness::Origin::Request {
                    source: crate::path_gate::op::Source::Control {
                        command: ControlCommand::Open,
                        nonce: minted.nonce,
                    },
                    op: OpId::OpenPath,
                },
                create_of("fresh.md", generation),
            )],
        );
        assert_eq!(
            log.admissions(),
            [create_of("fresh.md", generation)],
            "one create of the path, the root's key beside it"
        );
        assert_eq!(log.effects(), []);
        assert_eq!(log.branches(), [], "a command takes no row's branch");
        assert_eq!(
            std::fs::read_to_string(root.path().join("fresh.md")).ok(),
            Some(String::new()),
            "the file is made empty"
        );
        let mut after = before;
        after.push("fresh.md".to_owned());
        after.sort();
        assert_eq!(names_in(root.path()), after, "and nothing else is made");
        assert_eq!(window_commands(&mut events), [open_file("fresh.md")]);
        assert_eq!(
            resolutions(&tree),
            1,
            "the probe's resolution is the command's only one"
        );
    }

    /// `cs open` of a file that exists reaches the local body on one admit
    /// too, queues the file for the asking window and admits nothing at the
    /// gate: only a create holds a path. The path was resolved against the
    /// tree once.
    #[tokio::test]
    async fn an_open_of_an_existing_file_is_minted_one_admit_and_admits_no_path() {
        let (_cfg, root, state) = open_state();
        std::fs::write(root.path().join("notes.md"), "hello\n").expect("the file");
        let ctx = context(&state);
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let tree = pinned_root(&ctx.adapter);
        let before = names_in(root.path());
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let log = gate.test_witness();

        let response = test_request(open_of(root.path().join("notes.md")), &ctx).await;
        assert_eq!(told(response), "ok: open request queued for notes.md");
        let dispatches = log.dispatches();
        let [minted] = dispatches.as_slice() else {
            panic!("the open is minted one admit, not {dispatches:?}");
        };
        assert_eq!(
            (minted.command, minted.generation),
            (ControlCommand::Open, generation)
        );
        assert_eq!(log.admissions(), [], "an entry that exists holds no path");
        assert_eq!(log.effects(), []);
        assert_eq!(window_commands(&mut events), [open_file("notes.md")]);
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes.md")).ok(),
            Some("hello\n".to_owned())
        );
        assert_eq!(names_in(root.path()), before, "nothing is made");
        assert_eq!(resolutions(&tree), 1);
    }

    /// `cs open` of a path outside the workspace is handed to the host
    /// once, with the path, the asking window, the focus and the choice
    /// for a missing file as the command gave them, and never reaches the
    /// local body: it is minted no admit, nothing of the workspace is
    /// admitted or made, and the path was resolved against the tree once.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_that_leaves_the_workspace_is_forwarded_once_and_minted_no_admit() {
        let (_cfg, root, state) = open_state();
        let fake = Arc::new(crate::control_socket::FakeHost::routing(
            "outside.md",
            "w-outside",
            Some(("/terminal".into(), "standalone-token".into())),
        ));
        let host: Arc<dyn chan_library::HostControl> = fake.clone();
        let mut ctx = context(&state);
        ctx.adapter = ControlAdapter::new(
            state
                .workspace
                .test_with_scope(UnserveScope::Host(Arc::downgrade(&host))),
        );
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let tree = pinned_root(&ctx.adapter);
        let before = names_in(root.path());
        let log = ctx.adapter.tenant.gate.test_witness();
        let outside = tempfile::tempdir().expect("a directory outside the workspace");
        let path = outside.path().join("outside.md");

        let response = test_request(open_of(path.clone()), &ctx).await;
        assert_eq!(
            told(response),
            "ok: open request queued for outside.md in standalone window w-outside (opening)"
        );
        assert_eq!(
            fake.open_requests(),
            [(path.clone(), WINDOW.to_owned())],
            "the host is asked once, for the path and the window the command named"
        );
        assert_eq!(fake.open_focus(), [false]);
        assert_eq!(fake.open_missing(), [chan_library::MissingPath::Create]);
        assert_eq!(log.dispatches(), [], "a forwarded open is minted no admit");
        assert_eq!(log.admissions(), [], "a forward admits no path");
        assert_eq!(log.effects(), []);
        assert_eq!(
            window_commands(&mut events),
            [json!({
                "type": "window_command", "window_id": WINDOW, "command": "open_window",
                "focus": false, "window": "w-outside", "prefix": "/terminal",
                "token": "standalone-token", "path": "outside.md",
            })],
            "the one command is the host's window, offered to the asking page"
        );
        assert!(!path.exists(), "the tenant makes nothing outside its root");
        assert_eq!(names_in(root.path()), before, "and nothing inside it");
        assert_eq!(resolutions(&tree), 1);
    }

    /// An open's admit runs the local body only through the entry of the
    /// source that minted it. One the socket's dispatch minted, handed to
    /// the route's operation, and one a route's mint made, handed to the
    /// socket's side of the body, are each the tenant's own for the open,
    /// and each is refused as an invariant broken: nothing is admitted,
    /// nothing is made and no window command is queued. Each then makes its
    /// file through its own entry.
    #[tokio::test]
    async fn an_opens_admit_is_refused_by_the_entry_of_the_other_source() {
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let tenant = &ctx.adapter.tenant;
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let before = names_in(root.path());
        let generation = tenant.gate.test_generation();
        let log = tenant.gate.test_witness();
        let by_socket = root.path().join("socket.md");
        let by_route = root.path().join("route.md");

        // The socket's admit, at the route's operation.
        let minted = control_open_admit(&ctx.adapter, ControlCommand::Open, &by_socket).await;
        let refused = top_level(tenant.op_open_path(&state, minted))
            .await
            .expect_err("a control admit ran the route's operation");
        assert_eq!(
            http_answer(refused.into_response()).await,
            identity_mismatch()
        );

        // A route's admit, at the socket's side of the body.
        let minted = route_open_admit(&state, &by_route).await;
        assert_eq!(
            open_on(&ctx.adapter, &state, minted).await,
            Err("operation identity mismatch".to_owned())
        );

        assert_eq!(log.admissions(), [], "a refused admit admits no path");
        assert_eq!(log.effects(), []);
        assert_eq!(names_in(root.path()), before, "and makes nothing");
        assert_eq!(window_commands(&mut events), [] as [Value; 0]);

        // Each admit's like, at the entry of its own source. The state's
        // event channel holds one frame, so each open's is read before the
        // next is sent.
        let own = control_open_admit(&ctx.adapter, ControlCommand::Open, &by_socket).await;
        assert_eq!(
            open_on(&ctx.adapter, &state, own).await,
            Ok("open request queued for socket.md".to_owned())
        );
        assert_eq!(window_commands(&mut events), [open_file("socket.md")]);
        let own = route_open_admit(&state, &by_route).await;
        let opened = top_level(tenant.op_open_path(&state, own))
            .await
            .expect("the route's own admit opens");
        assert_eq!(opened, "open request queued for route.md");
        assert_eq!(
            window_commands(&mut events),
            [json!({
                "type": "window_command", "window_id": WINDOW, "command": "open_file",
                "focus": true, "path": "route.md",
            })]
        );
        assert_eq!(
            log.admissions(),
            [
                create_of("socket.md", generation),
                create_of("route.md", generation)
            ]
        );
        assert!(by_socket.is_file() && by_route.is_file());
    }

    /// Two tenants in one generation: an open's admit that one tenant's
    /// dispatch minted, handed to the other's side of the body, is refused
    /// as an invariant broken, before anything of the open runs: nothing is
    /// admitted at either gate, nothing is made in either workspace and no
    /// window command is queued. The tenant's own admit, minted the same
    /// way, makes the file. No command carries an admit across tenants;
    /// the test hands it over itself.
    #[tokio::test]
    async fn another_tenants_control_admit_opens_nothing() {
        let (_cfg, root, ours) = open_state();
        let (_their_cfg, their_root, theirs) = open_state();
        let (ctx, their_ctx) = (context(&ours), context(&theirs));
        let generation = ctx.adapter.tenant.gate.test_generation();
        assert_eq!(
            generation,
            their_ctx.adapter.tenant.gate.test_generation(),
            "fixture: both tenants are in one generation"
        );
        let _window = ours.session_registry.join(WINDOW, true, None).guard;
        let _their_window = theirs.session_registry.join(WINDOW, true, None).guard;
        let mut events = ours.events_tx.subscribe();
        let mut their_events = theirs.events_tx.subscribe();
        let (before, their_before) = (names_in(root.path()), names_in(their_root.path()));

        let foreign = control_open_admit(
            &their_ctx.adapter,
            ControlCommand::Open,
            &their_root.path().join("fresh.md"),
        )
        .await;
        assert_eq!(
            open_on(&ctx.adapter, &ours, foreign).await,
            Err("operation identity mismatch".to_owned())
        );
        for (adapter, dir, names) in [
            (&ctx.adapter, root.path(), &before),
            (&their_ctx.adapter, their_root.path(), &their_before),
        ] {
            let log = adapter.tenant.gate.test_witness();
            assert_eq!(log.admissions(), []);
            assert_eq!(log.effects(), []);
            assert_eq!(&names_in(dir), names, "nothing is made");
        }
        assert_eq!(window_commands(&mut events), [] as [Value; 0]);
        assert_eq!(window_commands(&mut their_events), [] as [Value; 0]);

        let own = control_open_admit(
            &ctx.adapter,
            ControlCommand::Open,
            &root.path().join("fresh.md"),
        )
        .await;
        assert_eq!(
            open_on(&ctx.adapter, &ours, own).await,
            Ok("open request queued for fresh.md".to_owned())
        );
        assert!(root.path().join("fresh.md").is_file());
        assert_eq!(
            ctx.adapter.tenant.gate.test_witness().admissions(),
            [create_of("fresh.md", generation)]
        );
        assert_eq!(window_commands(&mut events), [open_file("fresh.md")]);
    }

    /// Two tenants in one generation: an open of a missing file on the
    /// tenant's own admit, minted by its own dispatch, with the other
    /// tenant's state at hand for the create, is refused as an invariant
    /// broken once it comes to the create and before the create is
    /// admitted: nothing is admitted at either gate, nothing is made in
    /// either workspace and no window command is queued on either tenant.
    /// The same admit's like, with the tenant's own state, makes the file.
    /// No command hands a create another tenant's state; the test does.
    #[tokio::test]
    async fn a_control_open_creates_on_no_other_tenants_state() {
        let (_cfg, root, ours) = open_state();
        let (_their_cfg, their_root, theirs) = open_state();
        let ctx = context(&ours);
        let (gate, their_gate) = (&ours.workspace.gate, &theirs.workspace.gate);
        let generation = gate.test_generation();
        assert_eq!(
            generation,
            their_gate.test_generation(),
            "fixture: both tenants are in one generation"
        );
        let _window = ours.session_registry.join(WINDOW, true, None).guard;
        let _their_window = theirs.session_registry.join(WINDOW, true, None).guard;
        let mut events = ours.events_tx.subscribe();
        let mut their_events = theirs.events_tx.subscribe();
        let (before, their_before) = (names_in(root.path()), names_in(their_root.path()));
        let fresh = root.path().join("fresh.md");

        let own = control_open_admit(&ctx.adapter, ControlCommand::Open, &fresh).await;
        assert_eq!(
            open_on(&ctx.adapter, &theirs, own).await,
            Err("operation identity mismatch".to_owned())
        );
        for (gate, dir, names) in [
            (gate, root.path(), &before),
            (their_gate, their_root.path(), &their_before),
        ] {
            let log = gate.test_witness();
            assert_eq!(log.admissions(), []);
            assert_eq!(log.effects(), []);
            assert_eq!(&names_in(dir), names, "nothing is made");
        }
        assert_eq!(window_commands(&mut events), [] as [Value; 0]);
        assert_eq!(window_commands(&mut their_events), [] as [Value; 0]);

        let own = control_open_admit(&ctx.adapter, ControlCommand::Open, &fresh).await;
        assert_eq!(
            open_on(&ctx.adapter, &ours, own).await,
            Ok("open request queued for fresh.md".to_owned())
        );
        assert!(fresh.is_file());
        assert_eq!(
            gate.test_witness().admissions(),
            [create_of("fresh.md", generation)]
        );
        assert_eq!(window_commands(&mut events), [open_file("fresh.md")]);
        assert_eq!(their_gate.test_witness().admissions(), []);
        assert_eq!(names_in(their_root.path()), their_before);
        assert_eq!(window_commands(&mut their_events), [] as [Value; 0]);
    }

    /// The path of the row that deletes a window's layout over HTTP.
    const SESSION: &str = "/api/session";

    /// The layout blob the tests' window left in the workspace's store.
    const LAYOUT: &[u8] = br#"{"saved":true}"#;

    /// `cs window rm` of the tests' window, on a tenant with no desktop
    /// and no host: no window is removed, so the close comes to the delete
    /// of the layout the window left behind.
    fn close_of_the_window() -> ControlRequest {
        ControlRequest::WindowClose {
            id: WINDOW.into(),
            force: false,
            cancel_on_eof: false,
        }
    }

    /// What a close answers where it deleted the window's layout.
    fn deleted() -> String {
        format!("ok: deleted saved layout for {WINDOW} (no live window)")
    }

    /// What a close answers where it could not look for the layout.
    fn busy() -> String {
        format!("error: {}", crate::error::WORKSPACE_BUSY)
    }

    /// What a close answers where nothing by the window's id exists.
    fn no_match() -> String {
        format!("error: no window or saved layout for {WINDOW}")
    }

    /// The workspace the cell of `adapter`'s tenant holds.
    fn live_workspace(adapter: &ControlAdapter) -> Arc<Workspace> {
        let view = adapter.tenant.read_view().expect("a live workspace");
        Arc::clone(view.pinned_in().0)
    }

    /// Leave the tests' window as a window that is gone leaves it: marked
    /// persisted, with its layout in the workspace's store.
    fn leave_layout(state: &AppState, workspace: &Workspace) {
        state.terminal_sessions.mark_window_persisted(WINDOW);
        workspace
            .put_session(WINDOW, LAYOUT)
            .expect("the session store");
    }

    /// What a delete of the window's layout may change: whether the window
    /// is marked persisted, the blob the workspace's store keeps for it,
    /// and the blob the tenant's in-memory map keeps for it.
    #[derive(Debug, PartialEq, Eq)]
    struct Kept {
        persisted: bool,
        stored: Option<Vec<u8>>,
        ephemeral: Option<Vec<u8>>,
    }

    impl Kept {
        /// The window as [`leave_layout`] left it.
        fn untouched() -> Self {
            Self {
                persisted: true,
                stored: Some(LAYOUT.to_vec()),
                ephemeral: None,
            }
        }
    }

    /// What the tenant holds for the tests' window now, `workspace` being
    /// the workspace its layout was left in.
    fn kept(state: &AppState, workspace: &Workspace) -> Kept {
        Kept {
            persisted: state.terminal_sessions.is_window_persisted(WINDOW),
            stored: workspace.get_session(WINDOW).expect("the session store"),
            ephemeral: state
                .ephemeral_sessions
                .lock()
                .unwrap()
                .get(WINDOW)
                .cloned(),
        }
    }

    /// Every `session_changed` frame sent on the tenant's bus since
    /// `events` was subscribed or last read.
    fn session_frames(events: &mut broadcast::Receiver<String>) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            match events.try_recv() {
                Ok(frame) => {
                    let frame: Value = serde_json::from_str(&frame).expect("a JSON frame");
                    if frame["kind"] == "session_changed" {
                        frames.push(frame);
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return frames,
            }
        }
    }

    /// The one admit the dispatch of `adapter`'s tenant has minted, which
    /// was minted for a window close in `generation`: its record.
    fn the_closes_admit(adapter: &ControlAdapter, generation: u64, name: &str) -> DispatchRecord {
        let dispatches = adapter.tenant.gate.test_witness().dispatches();
        let [minted] = dispatches.as_slice() else {
            panic!("{name}: the close is minted one admit, not {dispatches:?}");
        };
        assert_eq!(
            (minted.command, minted.generation),
            (ControlCommand::WindowClose, generation),
            "{name}: the admit is the close's, in the generation the gate was in"
        );
        minted.clone()
    }

    /// The admit `adapter`'s dispatch mints under `command` for a delete of
    /// the tests' window's layout, made as the dispatch makes its own: in
    /// the generation the gate is in.
    fn control_delete_admit(
        adapter: &ControlAdapter,
        command: ControlCommand,
    ) -> Admit<SessionDelete> {
        let generation = adapter.tenant.gate.generation();
        Admit::from_dispatch(
            adapter.dispatched(command, generation),
            SessionQuery::for_window(WINDOW.into()),
        )
    }

    /// The admit of a delete of the tests' window's layout that a real
    /// `DELETE /api/session` to `state`'s own row of the workspace's table
    /// yields: the row is minted by its mint and taken by its extractor,
    /// in a handler registered at the row through a real assembly, which
    /// hands the row out in place of consuming it, and the row's own
    /// resolver then binds the admit.
    async fn route_delete_admit(state: &Arc<AppState>) -> Admit<SessionDelete> {
        let (handed, row) = tokio::sync::oneshot::channel();
        let handed = Arc::new(Mutex::new(Some(handed)));
        let capture = move |row: Row<DeleteSession>| {
            let handed = Arc::clone(&handed);
            async move {
                let handed = handed.lock().unwrap().take().expect("one request");
                let _ = handed.send(row);
            }
        };
        let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
        sent(state, assembly.delete(SESSION, capture), "DELETE", SESSION).await;
        let row = row.await.expect("the handler took the row");
        match row.resolve(SessionQuery::for_window(WINDOW.into())).await {
            ByTenant::Workspace(admit) => admit,
            ByTenant::Terminal(_) | ByTenant::Refused(_) => {
                panic!("the workspace's row gives the operation's admit")
            }
        }
    }

    /// A window close that finds no window to remove deletes the layout
    /// the window left in the workspace's store, on one admit minted for
    /// the close in the generation the gate is in, and writes the delete's
    /// one effect record under that admit's nonce. It admits no path and
    /// touches no window: the window stays marked persisted, the tenant's
    /// in-memory map is not written, and no change is announced.
    #[tokio::test]
    async fn a_window_close_deletes_the_layout_left_behind_and_touches_no_window() {
        let (_cfg, _root, state) = open_state();
        let ctx = context(&state);
        let workspace = live_workspace(&ctx.adapter);
        leave_layout(&state, &workspace);
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let log = gate.test_witness();
        let mut events = state.events_tx.subscribe();

        let response = test_request(close_of_the_window(), &ctx).await;
        assert_eq!(told(response), deleted());
        let minted = the_closes_admit(&ctx.adapter, generation, "a layout left behind");
        let record = EffectRecord {
            nonce: minted.nonce,
            generation,
            effect: Effect::Session {
                op: OpId::SessionDelete,
                key: WINDOW.into(),
            },
        };
        assert_eq!(
            log.effects_of(minted.nonce),
            std::slice::from_ref(&record),
            "the delete's one record, under the nonce of the close's admit"
        );
        assert_eq!(log.effects(), [record], "no effect of another command");
        assert_eq!(log.admissions(), [], "the delete admits no path");
        assert_eq!(log.branches(), [], "a command takes no row's branch");
        assert_eq!(
            kept(&state, &workspace),
            Kept {
                persisted: true,
                stored: None,
                ephemeral: None,
            },
            "the layout is gone, and the window is as it was"
        );
        assert_eq!(
            session_frames(&mut events),
            [] as [Value; 0],
            "the close's delete announces nothing"
        );
    }

    /// A window close that finds no window to remove and no layout in the
    /// workspace's store answers that nothing by the window's id exists.
    /// The close was minted its one admit, which reached the look for the
    /// layout; nothing is deleted, no effect is recorded and no window is
    /// touched.
    #[tokio::test]
    async fn a_window_close_that_finds_no_layout_answers_that_nothing_by_the_id_exists() {
        let (_cfg, _root, state) = open_state();
        let ctx = context(&state);
        let workspace = live_workspace(&ctx.adapter);
        state.terminal_sessions.mark_window_persisted(WINDOW);
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let log = gate.test_witness();
        let mut events = state.events_tx.subscribe();

        let response = test_request(close_of_the_window(), &ctx).await;
        assert_eq!(told(response), no_match());
        the_closes_admit(&ctx.adapter, generation, "no layout");
        assert_eq!(log.effects(), [], "nothing was deleted");
        assert_eq!(log.admissions(), []);
        assert_eq!(
            kept(&state, &workspace),
            Kept {
                persisted: true,
                stored: None,
                ephemeral: None,
            }
        );
        assert_eq!(session_frames(&mut events), [] as [Value; 0]);
    }

    /// The gate moves while a window close deletes the layout its window
    /// left behind: before the delete's first look at the gate, between
    /// that look and its read of the cell, and between its look for the
    /// layout and the delete itself. Whether the gate began a new
    /// generation or closed in its own, the close answers busy, the layout
    /// stays in the store, no effect is recorded and no window is touched.
    #[tokio::test]
    async fn a_window_close_whose_gate_moves_under_its_delete_answers_busy_and_keeps_the_layout() {
        for (at, place) in [
            (Step::Verified, "before the delete's first look at the gate"),
            (Step::Judged, "between that look and the read of the cell"),
            (
                Step::Released,
                "between the look for the layout and its delete",
            ),
        ] {
            for (moved, disturb) in [
                (
                    "a new generation",
                    (|gate: &PathGate| gate.test_advance_generation()) as fn(&PathGate),
                ),
                ("a closed gate", |gate: &PathGate| gate.test_close()),
            ] {
                let name = format!("{moved}, {place}");
                let (_cfg, _root, state) = open_state();
                let ctx = context(&state);
                let workspace = live_workspace(&ctx.adapter);
                leave_layout(&state, &workspace);
                let gate = &ctx.adapter.tenant.gate;
                let generation = gate.test_generation();
                let log = gate.test_witness();
                let steps = Arc::new(Mutex::new(Vec::new()));
                log.on_step({
                    let gate = Arc::downgrade(gate);
                    let steps = Arc::clone(&steps);
                    move |step: Step| {
                        steps.lock().unwrap().push(step);
                        if step == at {
                            disturb(&gate.upgrade().expect("the tenant's gate"));
                        }
                    }
                });
                let mut events = state.events_tx.subscribe();

                let response = test_request(close_of_the_window(), &ctx).await;
                assert_eq!(told(response), busy(), "{name}");
                assert_eq!(
                    steps.lock().unwrap().last(),
                    Some(&at),
                    "{name}: the delete went no further than its look after the move"
                );
                the_closes_admit(&ctx.adapter, generation, &name);
                assert_eq!(kept(&state, &workspace), Kept::untouched(), "{name}");
                assert_eq!(log.effects(), [], "{name}");
                assert_eq!(log.admissions(), [], "{name}");
                assert_eq!(session_frames(&mut events), [] as [Value; 0], "{name}");
            }
        }
    }

    /// A window close comes to its delete beside a gate that is closed,
    /// and answers busy whatever the cell holds: a live workspace with the
    /// window's layout in its store, or no workspace, owed one or not. A
    /// closed gate is not an answer that nothing by the window's id
    /// exists. Nothing is deleted, no effect is recorded and no window is
    /// touched. A live cell beside a closed gate is what a tenant's socket
    /// serves beside while the tenant loads its records, before its gate
    /// first opens.
    #[tokio::test]
    async fn a_window_close_beside_a_closed_gate_answers_busy_whatever_the_cell_holds() {
        for (name, live, owed) in [
            ("a live cell", true, false),
            ("an empty cell", false, false),
            ("an empty cell owed a workspace", false, true),
        ] {
            let (_cfg, _root, state) = open_state();
            let ctx = context(&state);
            let tenant = &ctx.adapter.tenant;
            let workspace = live_workspace(&ctx.adapter);
            leave_layout(&state, &workspace);
            let _emptied = (!live).then(|| {
                tenant.reopen_owed.store(owed, Ordering::SeqCst);
                let emptied = tenant.cell.try_write().expect("a free cell").take();
                emptied.expect("fixture: the cell held a workspace")
            });
            tenant.gate.test_close();
            let generation = tenant.gate.test_generation();
            let log = tenant.gate.test_witness();
            let mut events = state.events_tx.subscribe();

            let response = test_request(close_of_the_window(), &ctx).await;
            assert_eq!(told(response), busy(), "{name}");
            the_closes_admit(&ctx.adapter, generation, name);
            assert_eq!(kept(&state, &workspace), Kept::untouched(), "{name}");
            assert_eq!(log.effects(), [], "{name}");
            assert_eq!(log.admissions(), [], "{name}");
            assert_eq!(session_frames(&mut events), [] as [Value; 0], "{name}");
        }
    }

    /// A window close that comes to its delete beside an open gate and a
    /// cell that holds no workspace has no store to look in, and answers
    /// that nothing by the window's id exists, whether the tenant owes the
    /// cell a workspace or not. Nothing is deleted and no window is
    /// touched.
    #[tokio::test]
    async fn a_window_close_beside_an_empty_cell_and_an_open_gate_finds_nothing_by_the_id() {
        for owed in [false, true] {
            let name = format!("a reopen owed: {owed}");
            let (_cfg, _root, state) = open_state();
            let ctx = context(&state);
            let tenant = &ctx.adapter.tenant;
            let workspace = live_workspace(&ctx.adapter);
            leave_layout(&state, &workspace);
            tenant.reopen_owed.store(owed, Ordering::SeqCst);
            let emptied = tenant.cell.try_write().expect("a free cell").take();
            assert!(emptied.is_some(), "fixture: the cell held a workspace");
            let generation = tenant.gate.test_generation();
            let log = tenant.gate.test_witness();
            let mut events = state.events_tx.subscribe();

            let response = test_request(close_of_the_window(), &ctx).await;
            assert_eq!(told(response), no_match(), "{name}");
            assert!(tenant.gate.test_open(), "{name}: fixture: the gate is open");
            the_closes_admit(&ctx.adapter, generation, &name);
            assert_eq!(kept(&state, &workspace), Kept::untouched(), "{name}");
            assert_eq!(log.effects(), [], "{name}");
            assert_eq!(session_frames(&mut events), [] as [Value; 0], "{name}");
        }
    }

    /// The delete of a window's layout has an entry for each source that
    /// mints its admits, and each entry runs only its own source's. An
    /// admit the socket's dispatch minted, handed to the route's operation,
    /// and one a route's mint made, handed to the socket's entry, are each
    /// the tenant's own for the delete, and each is refused as an invariant
    /// broken: the layout stays in the store, the window stays marked
    /// persisted, nothing is announced and nothing is recorded. Each then
    /// runs through its own entry: the socket's deletes the layout and
    /// leaves the window, and the route's releases the window and
    /// announces the delete.
    #[tokio::test]
    async fn a_layout_deletes_admit_is_refused_by_the_entry_of_the_other_source() {
        let (_cfg, _root, state) = open_state();
        let ctx = context(&state);
        let tenant = &ctx.adapter.tenant;
        let workspace = live_workspace(&ctx.adapter);
        leave_layout(&state, &workspace);
        let log = tenant.gate.test_witness();
        let mut events = state.events_tx.subscribe();

        // The socket's admit, at the route's operation.
        let minted = control_delete_admit(&ctx.adapter, ControlCommand::WindowClose);
        let Err(refused) = tenant.op_session_delete(&state, minted).await else {
            panic!("a control admit ran the route's delete");
        };
        assert!(matches!(refused, SessionRefused::Op(OpRefused::Identity)));
        assert_eq!(
            http_answer(refused.into_response()).await,
            identity_mismatch()
        );

        // A route's admit, at the socket's entry.
        let minted = route_delete_admit(&state).await;
        let refused = tenant.op_session_delete_for_control(minted).await;
        assert!(
            matches!(refused, Err(SessionRefused::Op(OpRefused::Identity))),
            "{refused:?}"
        );

        assert_eq!(kept(&state, &workspace), Kept::untouched());
        assert_eq!(log.effects(), [], "a refused admit deletes nothing");
        assert_eq!(log.admissions(), []);
        assert_eq!(session_frames(&mut events), [] as [Value; 0]);

        // Each admit's like, at the entry of its own source.
        let own = control_delete_admit(&ctx.adapter, ControlCommand::WindowClose);
        let ended = tenant.op_session_delete_for_control(own).await;
        assert!(matches!(ended, Ok(StaleLayout::Deleted)), "{ended:?}");
        assert_eq!(
            kept(&state, &workspace),
            Kept {
                persisted: true,
                stored: None,
                ephemeral: None,
            },
            "the socket's entry deletes the layout and leaves the window"
        );
        assert_eq!(session_frames(&mut events), [] as [Value; 0]);
        workspace
            .put_session(WINDOW, LAYOUT)
            .expect("the session store");
        let own = route_delete_admit(&state).await;
        let Ok(SessionEnd::Done) = tenant.op_session_delete(&state, own).await else {
            panic!("the route's own admit did not run");
        };
        assert_eq!(
            kept(&state, &workspace),
            Kept {
                persisted: false,
                stored: None,
                ephemeral: None,
            },
            "the route's operation deletes the layout and releases the window"
        );
        assert_eq!(
            session_frames(&mut events),
            [json!({"kind": "session_changed", "w": WINDOW, "deleted": true})]
        );
        assert_eq!(log.effects().len(), 2, "one record of each entry's delete");
    }

    /// The dispatch names the command an admit is minted for, and the
    /// operation the admit reaches holds it to that name. An open's admit
    /// minted under the window close's name, and a layout delete's minted
    /// under the open's, are refused as an invariant broken: nothing is
    /// made, nothing is deleted, nothing is admitted or recorded and no
    /// frame is sent.
    #[tokio::test]
    async fn an_admit_minted_under_another_commands_name_is_refused() {
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let tenant = &ctx.adapter.tenant;
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let workspace = live_workspace(&ctx.adapter);
        leave_layout(&state, &workspace);
        let before = names_in(root.path());
        let log = tenant.gate.test_witness();
        let mut events = state.events_tx.subscribe();

        let misnamed = control_open_admit(
            &ctx.adapter,
            ControlCommand::WindowClose,
            &root.path().join("fresh.md"),
        )
        .await;
        assert_eq!(
            open_on(&ctx.adapter, &state, misnamed).await,
            Err("operation identity mismatch".to_owned())
        );
        let misnamed = control_delete_admit(&ctx.adapter, ControlCommand::Open);
        let refused = tenant.op_session_delete_for_control(misnamed).await;
        assert!(
            matches!(refused, Err(SessionRefused::Op(OpRefused::Identity))),
            "{refused:?}"
        );

        let named: Vec<_> = log
            .dispatches()
            .iter()
            .map(|record| record.command)
            .collect();
        assert_eq!(
            named,
            [ControlCommand::WindowClose, ControlCommand::Open],
            "fixture: the commands the two admits were minted under"
        );
        assert_eq!(names_in(root.path()), before, "nothing is made");
        assert_eq!(kept(&state, &workspace), Kept::untouched());
        assert_eq!(log.admissions(), []);
        assert_eq!(log.effects(), []);
        assert_eq!(window_commands(&mut events), [] as [Value; 0]);
    }

    /// The directory the tests' team is written at.
    const TEAM_DIR: &str = "teams/alpha";

    /// A team of two members that run their login shell, so that neither is
    /// an agent to poke: a lead and a hand.
    const TEAM: &str = r#"
team_name = "squad"
host_name = "Neo"
host_handle = "@@Neo"
tab_group = "squad"
created_at = "2026-05-29T00:00:00Z"

[[members]]
handle = "@@Boss"
command = ""
is_lead = true

[[members]]
handle = "@@Hand"
command = ""
is_lead = false
"#;

    /// [`TEAM`] as the command parses it.
    fn team() -> chan_workspace::TeamConfig {
        toml::from_str(TEAM).expect("a valid team")
    }

    /// [`TEAM`] with its members side by side in a grid of one row, which
    /// the command carves out of the asking window's only pane.
    fn positioned_team() -> String {
        TEAM.replace(
            "is_lead = true",
            "is_lead = true\nposition = { row = 0, col = 0 }",
        )
        .replace(
            "is_lead = false",
            "is_lead = false\nposition = { row = 0, col = 1 }",
        )
    }

    /// `cs terminal team new` of the team `config` describes at
    /// [`TEAM_DIR`], asked from `window`, to write the team or, with
    /// `script`, to print the script that would.
    fn team_new_of(config: &str, window: Option<&str>, script: bool) -> ControlRequest {
        ControlRequest::TerminalTeam {
            focus: false,
            dir: TEAM_DIR.into(),
            op: TeamOp::New,
            config_toml: Some(config.to_owned()),
            brief_content: None,
            script,
            window_id: window.map(str::to_owned),
            destination: None,
            tabs: false,
        }
    }

    /// Everything a written team's directory holds.
    const WHOLE_TEAM: [&str; 5] = [
        "bootstrap.md",
        "config.toml",
        "followups",
        "journals",
        "tasks",
    ];

    /// The one admission a write of a team at [`TEAM_DIR`] takes in a
    /// workspace that holds nothing, as the write route's own test of the
    /// operation expects it: a create over the two files, which it claims,
    /// and by their exact keys the folder it makes the others in, here the
    /// root, and each folder it makes.
    fn team_create(generation: u64) -> AdmissionRecord {
        AdmissionRecord {
            op: Op::Create,
            keys: [
                "",
                "teams",
                "teams/alpha",
                "teams/alpha/bootstrap.md",
                "teams/alpha/config.toml",
                "teams/alpha/followups",
                "teams/alpha/journals",
                "teams/alpha/tasks",
            ]
            .map(str::to_owned)
            .to_vec(),
            generation,
        }
    }

    /// The dispatch of `adapter`'s tenant has minted one admit, for a
    /// team's write, in `generation`.
    fn assert_one_team_admit(adapter: &ControlAdapter, generation: u64, name: &str) {
        let dispatches = adapter.tenant.gate.test_witness().dispatches();
        let [minted] = dispatches.as_slice() else {
            panic!("{name}: the team's write is minted one admit, not {dispatches:?}");
        };
        assert_eq!(
            (minted.command, minted.generation),
            (ControlCommand::TeamNew, generation),
            "{name}: the admit is the team write's, in the generation of the dispatch's view"
        );
    }

    /// The admit `adapter`'s dispatch mints for a write of the tests' team
    /// from no window, made as the dispatch makes its own: on the checked
    /// write, in the generation of one view of the tenant's cell.
    fn control_team_admit(adapter: &ControlAdapter) -> Admit<WriteTeamConfig> {
        let view = adapter.tenant.read_view().expect("a live workspace");
        let (_, generation) = view.pinned_in();
        let write = TeamWrite {
            dir: TEAM_DIR.to_owned(),
            config: team(),
            brief: None,
            keep_config: false,
            keep_bootstrap: false,
        };
        Admit::from_dispatch(
            adapter.dispatched(ControlCommand::TeamNew, generation),
            (write, None),
        )
    }

    /// Answer the pane query the tests' window is sent next with a layout
    /// of `panes` panes, through the window bus, as the window's page
    /// would. A query that is not sent ends the wait, and the test, red.
    async fn answer_pane_query(
        events: &mut broadcast::Receiver<String>,
        bus: &crate::window_bus::WindowBus,
        panes: usize,
    ) {
        let id = next_pane_query(events).await;
        reply_panes(bus, &id, panes);
    }

    /// The id of the pane query the tests' window is sent next, once it is
    /// sent: the command that sent it waits on its reply from then on. A
    /// query that is not sent ends the wait, and the test, red.
    async fn next_pane_query(events: &mut broadcast::Receiver<String>) -> String {
        let frame = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("the command asks the window for its panes")
            .expect("the pane query's frame");
        let frame: Value = serde_json::from_str(&frame).expect("a JSON frame");
        assert_eq!(
            (&frame["command"], &frame["window_id"]),
            (&json!("pane_query"), &json!(WINDOW)),
            "{frame}"
        );
        frame["request_id"]
            .as_str()
            .expect("the query's id")
            .to_owned()
    }

    /// Reply to the pane query `id` with a layout of `panes` panes, through
    /// the window bus, as the window's page would.
    fn reply_panes(bus: &crate::window_bus::WindowBus, id: &str, panes: usize) {
        let panes: Vec<Value> = (0..panes)
            .map(|pane| json!({"id": format!("pane-{pane}"), "active": pane == 0}))
            .collect();
        assert!(
            bus.complete(
                id,
                json!({"windowId": WINDOW, "activePaneId": "pane-0", "panes": panes}),
            ),
            "the query waits for its reply"
        );
    }

    /// The workspace `adapter`'s tenant holds in its cell now.
    fn cell_workspace(adapter: &ControlAdapter) -> Arc<Workspace> {
        let cell = adapter.tenant.cell.try_read().expect("a free cell");
        Arc::clone(&cell.as_ref().expect("a workspace in the cell").workspace)
    }

    /// A tenant over `state` whose terminals a team comes up in, with the
    /// tests' window connected: its context, the window's connection, and
    /// the window's events from now on.
    fn grid_tenant(
        state: &Arc<AppState>,
    ) -> (
        ControlSocketCtx,
        crate::session_presence::SessionGuard,
        broadcast::Receiver<String>,
    ) {
        let ctx = context(state);
        assert!(
            ctx.terminal_registry
                .set(Arc::clone(&state.terminal_sessions))
                .is_ok(),
            "a fresh registry cell"
        );
        let window = state.session_registry.join(WINDOW, true, None).guard;
        (ctx, window, state.events_tx.subscribe())
    }

    /// `cs terminal team new` reaches its write on one admit, minted for
    /// the command in the generation the dispatch read with the workspace,
    /// and writes the team through the operation the write route runs: the
    /// gate grants the one admission that route's write of the same team
    /// takes, a create over the team's two files and its folders, and the
    /// team's directory holds the two files as the route writes them. With
    /// no terminal registry the command reports the write and spawns
    /// nothing.
    #[tokio::test]
    async fn a_team_new_is_minted_one_admit_and_writes_its_team_under_the_routes_one_create() {
        use crate::routes::team_config::generate_bootstrap_md;

        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let before = names_in(root.path());
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let log = gate.test_witness();

        let response = test_request(team_new_of(TEAM, None, false), &ctx).await;
        assert_eq!(
            told(response),
            "ok: team \"squad\" written to teams/alpha (2 member(s)); no terminal registry to \
             spawn into"
        );
        assert_one_team_admit(&ctx.adapter, generation, "team new");
        assert_eq!(
            log.admissions(),
            [team_create(generation)],
            "the one create the route's write of this team takes"
        );
        assert_eq!(log.effects(), []);
        assert_eq!(log.branches(), [], "a command takes no row's branch");
        let dir = root.path().join(TEAM_DIR);
        assert_eq!(names_in(&dir), WHOLE_TEAM);
        assert_eq!(
            (
                std::fs::read_to_string(dir.join("config.toml")).ok(),
                std::fs::read_to_string(dir.join("bootstrap.md")).ok(),
            ),
            (
                Some(toml::to_string_pretty(&team()).expect("the team's toml")),
                Some(generate_bootstrap_md(TEAM_DIR, &team(), None)),
            ),
            "(config.toml, bootstrap.md)"
        );
        let mut after = before;
        after.push("teams".to_owned());
        after.sort();
        assert_eq!(
            names_in(root.path()),
            after,
            "and nothing else is made in the root"
        );
    }

    /// `cs terminal team new` answered ahead of its write is minted no
    /// admit: a config its validation refuses, and `--script`, which prints
    /// the script that would write the team. Neither reaches the dispatch,
    /// so nothing is admitted and nothing is written.
    #[tokio::test]
    async fn a_team_new_answered_ahead_of_its_write_is_minted_no_admit() {
        use crate::routes::team_config::generate_bootstrap_script;

        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let before = names_in(root.path());
        let log = ctx.adapter.tenant.gate.test_witness();

        let leaderless = TEAM.replace("is_lead = true", "is_lead = false");
        let answers = [
            told(test_request(team_new_of(&leaderless, None, false), &ctx).await),
            told(test_request(team_new_of(TEAM, None, true), &ctx).await),
        ];
        assert_eq!(
            answers,
            [
                "error: exactly one member must be marked as lead".to_owned(),
                format!(
                    "ok: {}",
                    generate_bootstrap_script(TEAM_DIR, &team(), None, false)
                ),
            ],
            "(a team with no lead, --script)"
        );
        assert_eq!(log.dispatches(), [], "neither reached its write");
        assert_eq!(log.admissions(), []);
        assert_eq!(log.effects(), []);
        assert_eq!(names_in(root.path()), before, "and nothing is written");
    }

    /// `cs terminal team new` refused in its body, past the dispatch, was
    /// minted its one admit and leaves it unused: nothing is admitted at
    /// the gate and nothing is written. A team with a grid asked into a
    /// window of two panes is refused by the grid's check, with no terminal
    /// spawned, and a team asked of a tenant whose state is gone is
    /// answered the sentence of a busy workspace.
    #[tokio::test]
    async fn a_team_new_refused_in_its_body_leaves_its_admit_unused_and_writes_nothing() {
        // A grid that refuses.
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        assert!(
            ctx.terminal_registry
                .set(Arc::clone(&state.terminal_sessions))
                .is_ok(),
            "a fresh registry cell"
        );
        let _window = state.session_registry.join(WINDOW, true, None).guard;
        let mut events = state.events_tx.subscribe();
        let before = names_in(root.path());
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let positioned = positioned_team();
        let command = test_request(team_new_of(&positioned, Some(WINDOW), false), &ctx);
        let layout = answer_pane_query(&mut events, &ctx.window_bus, 2);
        let (response, ()) = tokio::join!(command, layout);
        let answer = told(response);
        assert!(
            answer.starts_with(&format!(
                "error: the team config positions its members into a pane grid, but window \
                 {WINDOW} has 2 panes;"
            )),
            "{answer}"
        );
        assert_one_team_admit(&ctx.adapter, generation, "a grid that refuses");
        assert_eq!(gate.test_witness().admissions(), []);
        assert_eq!(gate.test_witness().effects(), []);
        assert_eq!(
            names_in(root.path()),
            before,
            "a refused grid writes nothing"
        );
        assert!(
            state.terminal_sessions.roster().is_empty(),
            "and spawns no terminal"
        );

        // A tenant whose state is gone.
        let (_cfg, root, state) = open_state();
        let ctx = context(&state);
        let before = names_in(root.path());
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        drop(state);
        assert_eq!(
            ctx.app_state.get().map(|state| state.upgrade().is_some()),
            Some(false),
            "fixture: the tenant's state was installed and is gone"
        );
        let response = test_request(team_new_of(TEAM, None, false), &ctx).await;
        assert_eq!(told(response), busy());
        assert_one_team_admit(&ctx.adapter, generation, "a state that is gone");
        assert_eq!(gate.test_witness().admissions(), []);
        assert_eq!(gate.test_witness().effects(), []);
        assert_eq!(
            names_in(root.path()),
            before,
            "a tenant that is gone writes nothing"
        );
    }

    /// Two tenants in one generation: a team write's admit that one
    /// tenant's dispatch minted, handed to the other's operation, is
    /// refused as an invariant broken, in the sentence the socket reports,
    /// before anything of the write runs: nothing is admitted at either
    /// gate and nothing is written in either workspace. The tenant's own
    /// admit, minted the same way, writes the team under the write's one
    /// create. No command carries an admit across tenants; the test hands
    /// it over itself.
    #[tokio::test]
    async fn another_tenants_control_admit_writes_no_team() {
        let (_cfg, root, ours) = open_state();
        let (_their_cfg, their_root, theirs) = open_state();
        let (ctx, their_ctx) = (context(&ours), context(&theirs));
        let generation = ctx.adapter.tenant.gate.test_generation();
        assert_eq!(
            generation,
            their_ctx.adapter.tenant.gate.test_generation(),
            "fixture: both tenants are in one generation"
        );
        let (before, their_before) = (names_in(root.path()), names_in(their_root.path()));

        let foreign = control_team_admit(&their_ctx.adapter);
        let refused = top_level(ours.workspace.op_write_team_config(&ours, foreign))
            .await
            .expect_err("another tenant's admit wrote a team");
        assert_eq!(refused.into_message(), "operation identity mismatch");
        for (adapter, dir, names) in [
            (&ctx.adapter, root.path(), &before),
            (&their_ctx.adapter, their_root.path(), &their_before),
        ] {
            let log = adapter.tenant.gate.test_witness();
            assert_eq!(log.admissions(), []);
            assert_eq!(log.effects(), []);
            assert_eq!(&names_in(dir), names, "nothing is written");
        }

        let own = control_team_admit(&ctx.adapter);
        let written = top_level(ours.workspace.op_write_team_config(&ours, own))
            .await
            .expect("the tenant's own admit writes the team");
        assert_eq!(written, TEAM_DIR);
        assert_eq!(
            ctx.adapter.tenant.gate.test_witness().admissions(),
            [team_create(generation)]
        );
        assert_eq!(names_in(&root.path().join(TEAM_DIR)), WHOLE_TEAM);
        assert_eq!(
            names_in(their_root.path()),
            their_before,
            "the other tenant's workspace is as it was"
        );
    }

    /// `cs terminal team load` of a team with a grid, asked from a window,
    /// lets the tenant's workspace go before it waits on the window's pane
    /// reply: while it waits there it holds none of the workspace's handles,
    /// so a storage reset's or a metadata import's drain, which waits for
    /// the cell's handle to be the workspace's last, goes through. The
    /// window's two panes then refuse the grid, and no terminal is spawned.
    #[tokio::test]
    async fn a_grid_team_load_waits_on_the_window_holding_no_workspace() {
        let (_cfg, root, state) = open_state();
        let (ctx, _window, mut events) = grid_tenant(&state);
        let saved = root.path().join(TEAM_DIR);
        std::fs::create_dir_all(&saved).expect("the team's directory");
        std::fs::write(saved.join("config.toml"), positioned_team()).expect("the team's config");
        let workspace = cell_workspace(&ctx.adapter);
        let handles = Arc::strong_count(&workspace);

        let load = ControlRequest::TerminalTeam {
            focus: false,
            dir: TEAM_DIR.into(),
            op: TeamOp::Load,
            config_toml: None,
            brief_content: None,
            script: false,
            window_id: Some(WINDOW.into()),
            destination: None,
            tabs: false,
        };
        let command = test_request(load, &ctx);
        let layout = async {
            let query = next_pane_query(&mut events).await;
            let waiting = Arc::strong_count(&workspace);
            reply_panes(&ctx.window_bus, &query, 2);
            waiting
        };
        let (response, waiting) = tokio::join!(command, layout);
        assert_eq!(
            waiting, handles,
            "the workspace's handles while the load waits on the window, against before it"
        );
        let answer = told(response);
        assert!(
            answer.starts_with(&format!(
                "error: the team config positions its members into a pane grid, but window \
                 {WINDOW} has 2 panes;"
            )),
            "{answer}"
        );
        assert!(
            state.terminal_sessions.roster().is_empty(),
            "and no terminal is spawned"
        );
    }

    /// `cs terminal team new` whose grid check waits on the window's pane
    /// reply while a storage reset or a metadata import takes the tenant's
    /// cell, and holds it past the reply: the write meets the held cell and
    /// the command answers the sentence the HTTP handlers answer it, with its
    /// admit unused, nothing written and no member spawned. While it waits on
    /// the window the command holds none of the workspace's handles.
    #[tokio::test]
    async fn a_team_new_whose_cell_is_taken_while_it_waits_on_the_window_answers_busy() {
        let (_cfg, root, state) = open_state();
        let (ctx, _window, mut events) = grid_tenant(&state);
        let before = names_in(root.path());
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();
        let workspace = cell_workspace(&ctx.adapter);
        let handles = Arc::strong_count(&workspace);

        let command = test_request(team_new_of(&positioned_team(), Some(WINDOW), false), &ctx);
        let layout = async {
            let query = next_pane_query(&mut events).await;
            let waiting = Arc::strong_count(&workspace);
            let held = HeldCell::hold(&ctx.adapter);
            reply_panes(&ctx.window_bus, &query, 1);
            (waiting, held)
        };
        let (response, (waiting, held)) = tokio::join!(command, layout);
        held.let_go();
        assert_eq!(
            waiting, handles,
            "the workspace's handles while the command waits on the window, against before it"
        );
        assert_eq!(told(response), busy());
        assert_one_team_admit(&ctx.adapter, generation, "a cell taken past the reply");
        assert_eq!(gate.test_witness().admissions(), []);
        assert_eq!(gate.test_witness().effects(), []);
        assert_eq!(names_in(root.path()), before, "nothing is written");
        assert!(
            state.terminal_sessions.roster().is_empty(),
            "and no member is spawned"
        );
    }

    /// `cs terminal team new` whose grid check waits on the window's pane
    /// reply while the tenant's cell is left empty answers what its
    /// dispatch answers that empty cell: that the workspace is being
    /// reopened where the tenant owes it one, in the sentence the HTTP
    /// handlers answer, and that the cell is unavailable where it owes none.
    /// Nothing is written and no member is spawned.
    #[tokio::test]
    async fn a_team_new_whose_cell_empties_while_it_waits_on_the_window_answers_as_its_dispatch() {
        let reopening = http_sentence(&StateAccessError::Reopening).await;
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for (owed, sentence) in [
            (true, reopening.as_str()),
            (false, "workspace cell unavailable"),
        ] {
            let (_cfg, root, state) = open_state();
            let (ctx, _window, mut events) = grid_tenant(&state);
            let before = names_in(root.path());
            let gate = &ctx.adapter.tenant.gate;

            let command = test_request(team_new_of(&positioned_team(), Some(WINDOW), false), &ctx);
            let layout = async {
                let query = next_pane_query(&mut events).await;
                let emptied = ctx
                    .adapter
                    .tenant
                    .cell
                    .try_write()
                    .expect("a free cell")
                    .take();
                ctx.adapter.tenant.reopen_owed.store(owed, Ordering::SeqCst);
                reply_panes(&ctx.window_bus, &query, 1);
                emptied
            };
            let (response, emptied) = tokio::join!(command, layout);
            assert!(emptied.is_some(), "fixture: the cell held a workspace");
            answers.push((owed, told(response)));
            expected.push((owed, format!("error: {sentence}")));
            assert_eq!(gate.test_witness().admissions(), []);
            assert_eq!(gate.test_witness().effects(), []);
            assert_eq!(names_in(root.path()), before, "nothing is written");
            assert!(
                state.terminal_sessions.roster().is_empty(),
                "and no member is spawned"
            );
        }
        assert_eq!(
            answers, expected,
            "(whether a reopen is owed, the command's answer)"
        );
    }

    /// `cs terminal team new` minted its admit in one generation and, while
    /// its grid check waits on the window's pane reply, a reset swaps the
    /// tenant's cell to a second root's workspace and the gate opens in the
    /// next generation. The write runs on the workspace the cell holds then,
    /// but its one admission is made in the generation of the dispatch's
    /// admit, which the gate left: the command answers the busy words of
    /// that refusal, nothing is admitted, the team is written in neither
    /// root, and no member is spawned.
    #[tokio::test]
    async fn a_team_new_whose_generation_moved_while_it_waits_on_the_window_writes_nothing() {
        let (_cfg, root, state) = open_state();
        let (ctx, _window, mut events) = grid_tenant(&state);
        let other_cfg = tempfile::tempdir().expect("a second config");
        let other_root = tempfile::tempdir().expect("a second root");
        let library = chan_workspace::Library::open_at(other_cfg.path().join("config.toml"))
            .expect("a second library");
        library
            .register_workspace(other_root.path())
            .expect("the second root registered");
        let other = library
            .open_workspace(other_root.path())
            .expect("the second root's workspace");
        let (before, other_before) = (names_in(root.path()), names_in(other_root.path()));
        let gate = &ctx.adapter.tenant.gate;
        let generation = gate.test_generation();

        let command = test_request(team_new_of(&positioned_team(), Some(WINDOW), false), &ctx);
        let layout = async {
            let query = next_pane_query(&mut events).await;
            {
                let mut cell = ctx.adapter.tenant.cell.try_write().expect("a free cell");
                let indexer = Arc::clone(&cell.as_ref().expect("a workspace in the cell").indexer);
                *cell = Some(crate::path_gate::WorkspaceCell {
                    workspace: Arc::clone(&other),
                    watch_handle: None,
                    indexer,
                });
                gate.test_advance_generation();
            }
            reply_panes(&ctx.window_bus, &query, 1);
        };
        let (response, ()) = tokio::join!(command, layout);
        assert_eq!(told(response), "error: path busy");
        assert_eq!(
            (gate.test_generation(), gate.test_open()),
            (generation + 1, true),
            "fixture: the gate is open in the next generation"
        );
        assert!(
            Arc::ptr_eq(&cell_workspace(&ctx.adapter), &other),
            "fixture: the cell holds the second root's workspace"
        );
        assert_one_team_admit(
            &ctx.adapter,
            generation,
            "a generation moved past the reply",
        );
        assert_eq!(gate.test_witness().admissions(), []);
        assert_eq!(
            names_in(root.path()),
            before,
            "nothing is written in the first root"
        );
        assert_eq!(
            names_in(other_root.path()),
            other_before,
            "nor in the second"
        );
        assert!(
            state.terminal_sessions.roster().is_empty(),
            "and no member is spawned"
        );
    }

    /// The body of `cs terminal team new` handed an admit that a route's
    /// mint made, not the control socket's dispatch, runs nothing: it
    /// answers what every control entry answers an admit of another source,
    /// asks no window for its panes, writes nothing and spawns no member.
    /// The team has a grid and the window is connected, so a body that ran
    /// would ask the window first.
    #[tokio::test]
    async fn a_team_new_body_handed_a_routes_admit_runs_nothing() {
        use crate::path_gate::endpoint::PostTeamConfigWrite;
        use crate::path_gate::http::test_support::minted_admit;

        let (_cfg, root, state) = open_state();
        let (ctx, _window, mut events) = grid_tenant(&state);
        let before = names_in(root.path());
        let config: chan_workspace::TeamConfig =
            toml::from_str(&positioned_team()).expect("a valid team");
        let write = TeamWrite {
            dir: TEAM_DIR.to_owned(),
            config: config.clone(),
            brief: None,
            keep_config: false,
            keep_bootstrap: false,
        };
        let routes = minted_admit::<PostTeamConfigWrite>(
            &state,
            "/api/team-config/write",
            (write, Some(WINDOW.to_owned())),
        )
        .await;
        let log = ctx.adapter.tenant.gate.test_witness();

        let response = crate::control_socket::test_team_new(
            routes,
            root.path().display().to_string(),
            config,
            Some(WINDOW.to_owned()),
            &ctx,
        )
        .await;
        assert_eq!(told(response), "error: operation identity mismatch");
        assert_eq!(
            window_commands(&mut events),
            [] as [Value; 0],
            "no window is asked for its panes"
        );
        assert_eq!(log.admissions(), []);
        assert_eq!(log.effects(), []);
        assert_eq!(names_in(root.path()), before, "nothing is written");
        assert!(
            state.terminal_sessions.roster().is_empty(),
            "and no member is spawned"
        );
    }

    /// The body of `cs terminal team new` handed a control admit that is
    /// not its context's own for the team's write runs nothing: one another
    /// tenant's dispatch minted for a team's write, and one the tenant's
    /// own dispatch minted under the open's name. Each answers the sentence
    /// of an invariant broken, asks no window of either tenant for its
    /// panes, admits nothing at either gate, writes nothing and spawns no
    /// member. The team has a grid and the window is connected, so a body
    /// that ran would ask the window first.
    #[tokio::test]
    async fn a_team_new_body_handed_another_tenants_or_commands_admit_asks_no_window() {
        let (_cfg, root, state) = open_state();
        let (_their_cfg, their_root, theirs) = open_state();
        let (ctx, _window, mut events) = grid_tenant(&state);
        let their_ctx = context(&theirs);
        let _their_window = theirs.session_registry.join(WINDOW, true, None).guard;
        let mut their_events = theirs.events_tx.subscribe();
        let (gate, their_gate) = (&state.workspace.gate, &theirs.workspace.gate);
        assert_eq!(
            gate.test_generation(),
            their_gate.test_generation(),
            "fixture: both tenants are in one generation"
        );
        let (before, their_before) = (names_in(root.path()), names_in(their_root.path()));
        let config: chan_workspace::TeamConfig =
            toml::from_str(&positioned_team()).expect("a valid team");
        let misnamed = {
            let view = ctx.adapter.tenant.read_view().expect("a live workspace");
            let (_, generation) = view.pinned_in();
            let write = TeamWrite {
                dir: TEAM_DIR.to_owned(),
                config: config.clone(),
                brief: None,
                keep_config: false,
                keep_bootstrap: false,
            };
            Admit::<WriteTeamConfig>::from_dispatch(
                ctx.adapter.dispatched(ControlCommand::Open, generation),
                (write, Some(WINDOW.to_owned())),
            )
        };
        let admits = [
            ("another tenant's", control_team_admit(&their_ctx.adapter)),
            ("another command's", misnamed),
        ];

        for (name, admit) in admits {
            let response = crate::control_socket::test_team_new(
                admit,
                root.path().display().to_string(),
                config.clone(),
                Some(WINDOW.to_owned()),
                &ctx,
            )
            .await;
            assert_eq!(
                told(response),
                "error: operation identity mismatch",
                "{name}"
            );
            assert_eq!(
                window_commands(&mut events),
                [] as [Value; 0],
                "{name}: no window is asked for its panes"
            );
        }
        assert_eq!(window_commands(&mut their_events), [] as [Value; 0]);
        for (gate, dir, names) in [
            (gate, root.path(), &before),
            (their_gate, their_root.path(), &their_before),
        ] {
            let log = gate.test_witness();
            assert_eq!(log.admissions(), []);
            assert_eq!(log.effects(), []);
            assert_eq!(&names_in(dir), names, "nothing is written");
        }
        assert!(
            state.terminal_sessions.roster().is_empty(),
            "and no member is spawned"
        );
    }

    /// A temporary directory only its owner may enter.
    #[cfg(unix)]
    fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }

    #[cfg(unix)]
    #[test]
    fn abs_to_workspace_rel_bounds_paths_to_the_workspace_root() {
        // A workspace transfer must stay within the workspace root: in-root
        // paths relativize, an escape is rejected, and the root itself (where
        // `.` resolves) is the empty rel.
        let root = private_tempdir().unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/a.md"), b"x").unwrap();

        assert_eq!(
            abs_to_workspace_rel(root.path(), &root.path().join("notes/a.md")).unwrap(),
            "notes/a.md"
        );
        assert_eq!(abs_to_workspace_rel(root.path(), root.path()).unwrap(), "");

        let outside = private_tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"x").unwrap();
        let err = abs_to_workspace_rel(root.path(), &outside.path().join("secret")).unwrap_err();
        // Typed, so `cs open` can route an escape instead of refusing it -- and
        // still the exact string every other caller has always sent.
        assert_eq!(err, WorkspaceRelError::Escape);
        assert_eq!(err.to_string(), "path escapes workspace root");

        // A relative path is refused -- the CLI always absolutizes first.
        assert_eq!(
            abs_to_workspace_rel(root.path(), std::path::Path::new("notes/a.md")).unwrap_err(),
            WorkspaceRelError::NotAbsolute
        );
        // A missing PARENT is unresolvable, not an escape: there is nothing to
        // route, so this stays an error on every surface.
        let missing =
            abs_to_workspace_rel(root.path(), &root.path().join("nope/x.md")).unwrap_err();
        assert!(
            matches!(missing, WorkspaceRelError::Unresolvable(ref m) if m.contains("canonicalize path")),
            "{missing:?}"
        );
    }
}

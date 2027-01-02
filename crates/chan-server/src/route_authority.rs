//! The declared caller authority and workspace effect of every route
//! chan-server mounts.
//!
//! A devserver serves the same app on its loopback bind and, through the
//! gateway tunnel, to callers the gateway authenticated. `auth_middleware`
//! admits every tunnel request past the tenant bearer because the gateway is
//! the trust boundary, and the gateway in turn leaves the decision between
//! the kinds of tunnel caller to the devserver. [`Authority`] names those
//! kinds and what each meets.
//!
//! What a caller may do with a route cannot be read off the HTTP verb: some
//! reads are POSTs (workspace search, the team-config read, draft
//! inspection) and some GETs confer shell or write access (the terminal and
//! document WebSocket upgrades).
//!
//! So each route's authority and its effect ([`RouteEffect`]) are written
//! down, one row per `(verb, path)` a router mounts, in the table for that
//! router. A router registers its routes against its table: a tenant's
//! assembly (`crate::path_gate`) looks each registration up and binds what
//! it issues to the row, and the launcher and the devserver pass theirs
//! through [`checked`] and their fallbacks through [`checked_fallback`]. A
//! registration with no row serves a 500 and nothing else, so a route cannot
//! be added without somebody classifying it. A test walks each assembled
//! router and fails on a mounted route with no row and on a row with no
//! route, a second holds each tenant table's effects to a fixture written
//! apart from it, and a third sends every row through its router as each
//! kind of caller and fails where the router's gates disagree with the row.

/// An HTTP verb a route answers. HEAD is served by the GET handler unless a
/// route registers its own, so a GET row covers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Verb {
    Get,
    /// No row names it: only the walker's probes send it.
    #[cfg(test)]
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Trace,
    Connect,
    /// Only on the [`FALLBACK`] row: a router's fallback answers every verb
    /// on every path no route matched.
    Any,
}

/// What each kind of caller meets on a route. There are three kinds:
///
/// - A **local** caller carries no `TunnelOrigin`: it came in on the loopback
///   bind, holding whatever bearer the router asks for.
/// - The **owner** is a tunnel caller whose verified subject is the
///   devserver's owner. The assertion also names the client the owner's
///   gateway session was minted for: the owner's desktop app, a phone app, a
///   browser, or unknown (a gateway that does not state it).
/// - A **grantee** is a tunnel caller with any other verified subject, on any
///   client. The gateway admits only the owner and a grantee to a devserver
///   session, and a grant is all-or-nothing: one binary, shell-equivalent
///   authority over the devserver
///   (`gateway/migrations/0014_drop_devserver_grant_roles.sql`). A grantee
///   meets what the owner meets everywhere except the reverse-tunnel legs,
///   where `require_owner_app` refuses the grantee's session. That leg
///   gate does not govern who can send the window-addressed trigger.
///
/// There is no anonymous tunnel caller. The gateway forwards nothing without a
/// signed-in principal, extension frames included (it binds their links to the
/// user who opened them), and the devserver's tunnel layer refuses an
/// assertion whose subject names no user with 401 before any of these routers
/// runs (`mark_tunnel_origin` in `devserver.rs`).
///
/// A row records what the router does with each caller, not what the gateway
/// forwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Authority {
    /// Answered before any caller authority is consulted: static assets, the
    /// devserver's liveness and identity probes, and the fallback that
    /// dispatches into the tenants (whose own tables then apply).
    Public,
    /// Every caller reaches the handler: no gate on the route tells the owner
    /// and a grantee apart, or one client from another.
    NonOwner,
    /// The owner calling from the desktop app or a phone app and a local
    /// caller reach the handler; the owner from a browser or an unknown
    /// client, and a grantee on any client, are refused with 403. On
    /// reverse-tunnel routes this keeps those sessions from attaching a leg;
    /// it does not govern the window-addressed trigger that asks the owner's
    /// app to dial.
    AppOwner,
    /// Only a local caller holding the devserver's bearer reaches the
    /// handler. The gateway strips client credentials, so no tunnel caller
    /// does, the owner included.
    Local,
}

/// What a route may do to the tenant's workspace, whatever its verb. A
/// row states exactly one, and nothing derives it from the verb: some reads
/// are POSTs and some GETs write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RouteEffect {
    /// One typed operation, run through the row's ticket.
    Gated(OpId),
    /// Two or more arms, one of which the row's resolver picks for each
    /// request from what the request names.
    Mixed(&'static [Arm]),
    /// Reads of the workspace, and the upkeep of what the workspace derives
    /// from its own files. No operation is admitted.
    Read,
    /// Work on something other than the tenant's workspace.
    External(ExternalKind),
    /// No workspace state: configuration, the buses, client sessions.
    Control,
    /// The embedded shell and its assets.
    Static,
    /// The launcher's and the devserver's own dispatch and management.
    HostAdmin,
}

impl RouteEffect {
    /// Whether a request to the row may run a typed operation, and so holds
    /// a ticket: a gated row, or a mixed row with a gated or pinned arm.
    pub(crate) fn ticketed(self) -> bool {
        match self {
            Self::Gated(_) => true,
            Self::Mixed(arms) => arms.iter().any(|Arm(_, effect)| match effect {
                ArmEffect::Gated(_) | ArmEffect::Pinned(_) => true,
                ArmEffect::External(_)
                | ArmEffect::Control
                | ArmEffect::Forward
                | ArmEffect::Refuse => false,
            }),
            Self::Read | Self::External(_) | Self::Control | Self::Static | Self::HostAdmin => {
                false
            }
        }
    }

    /// What a request to the row does on `branch`: the effect of the arm a
    /// mixed row states for it. None where the row states no arm for the
    /// branch, and on every row that is not mixed.
    pub(crate) fn arm(self, branch: Branch) -> Option<ArmEffect> {
        match self {
            Self::Mixed(arms) => arms
                .iter()
                .find(|Arm(taken, _)| *taken == branch)
                .map(|Arm(_, effect)| *effect),
            Self::Gated(_)
            | Self::Read
            | Self::External(_)
            | Self::Control
            | Self::Static
            | Self::HostAdmin => None,
        }
    }
}

/// One arm of a [`RouteEffect::Mixed`] row: the branch a request takes and
/// what that branch does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Arm(pub(crate) Branch, pub(crate) ArmEffect);

/// Which way a request to a [`RouteEffect::Mixed`] row goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Branch {
    /// A path in the tenant's workspace.
    Workspace,
    /// A draft, by its name and lifetime id.
    Draft,
    /// A filesystem destination that resolves inside the served workspace.
    FsInside,
    /// A filesystem destination inside another registered workspace.
    FsOtherRoot,
    /// A filesystem destination outside every registered workspace.
    FsOutside,
    /// A filesystem path taken as it is, with no look at where it lies.
    Filesystem,
    /// The standalone Files surface of a terminal tenant.
    Standalone,
    /// A terminal tenant that serves no Files surface.
    NoFiles,
    /// A link of the graph, opened in the asking window.
    GraphLink,
    /// A VNC target URI (`vnc://` or `vnc+unix://`), opened in the asking window.
    VncUri,
    /// A target outside the workspace, handed to the host.
    HostOpen,
}

/// What one arm of a [`RouteEffect::Mixed`] row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArmEffect {
    /// One typed operation, admitted at the gate.
    Gated(OpId),
    /// One typed operation that holds a pin and admits nothing at the gate.
    Pinned(OpId),
    /// Work on something other than the tenant's workspace.
    External(ExternalKind),
    /// No workspace state.
    Control,
    /// The request goes to the host, whose destination tenant applies its
    /// own table.
    Forward,
    /// A stable refusal.
    Refuse,
}

/// What an external effect works on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExternalKind {
    /// The tenant's terminal sessions.
    Pty,
    /// An extension's own process, through the capability proxy.
    Extension,
    /// A terminal tenant's standalone Files surface and its draft store.
    Standalone,
    /// The filesystem outside any workspace's authority.
    Filesystem,
    /// The same NonOwner callers can already run a shell via the PTY.
    /// The bridge excludes local chan sockets and requires the server's
    /// RFB greeting before sending any client data.
    Vnc,
}

/// One typed operation on a tenant's workspace. Each is named by at least
/// one row or arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpId {
    WriteFile,
    DeletePath,
    CreatePath,
    UploadFile,
    FsCreateUpload,
    MovePaths,
    TransferPaths,
    ResolveConflict,
    PromoteDraft,
    AttachFile,
    ImportContacts,
    WriteTeamConfig,
    OpenPath,
    ReadFile,
    ReadDraft,
    DocSocket,
    SceneSocket,
    DocSync,
    StorageReset,
    MetadataImport,
    DraftCreate,
    DiagramCreate,
    DraftDiscard,
    DraftWrite,
    DraftAttach,
    SessionPut,
    SessionDelete,
    RequestRebuild,
    SetReports,
    SetScreensaver,
    SetScreensaverPin,
    ClearScreensaverPin,
    SetExcludedDirs,
    PreflightDecision,
    #[cfg(feature = "embeddings")]
    SetSemantic,
    #[cfg(feature = "embeddings")]
    SetSemanticModel,
    #[cfg(feature = "embeddings")]
    DownloadSemanticModel,
}

/// What kind of work a typed operation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpClass {
    /// A write of workspace paths, admitted at the gate.
    Direct,
    /// A read that holds a ticket.
    TicketRead,
    /// A document or drawing socket, or one sync exchange of a document.
    Session,
    /// A swap of the tenant's workspace cell.
    Lifecycle,
    /// A write of the draft store or of a window's layout blob.
    Sidecar,
    /// A write of settings or of state the workspace derives.
    Admin,
}

impl OpId {
    /// The operation's class.
    pub(crate) const fn class(self) -> OpClass {
        match self {
            Self::WriteFile
            | Self::DeletePath
            | Self::CreatePath
            | Self::UploadFile
            | Self::FsCreateUpload
            | Self::MovePaths
            | Self::TransferPaths
            | Self::ResolveConflict
            | Self::PromoteDraft
            | Self::AttachFile
            | Self::ImportContacts
            | Self::WriteTeamConfig
            | Self::OpenPath => OpClass::Direct,
            Self::ReadFile | Self::ReadDraft => OpClass::TicketRead,
            Self::DocSocket | Self::SceneSocket | Self::DocSync => OpClass::Session,
            Self::StorageReset | Self::MetadataImport => OpClass::Lifecycle,
            Self::DraftCreate
            | Self::DiagramCreate
            | Self::DraftDiscard
            | Self::DraftWrite
            | Self::DraftAttach
            | Self::SessionPut
            | Self::SessionDelete => OpClass::Sidecar,
            Self::RequestRebuild
            | Self::SetReports
            | Self::SetScreensaver
            | Self::SetScreensaverPin
            | Self::ClearScreensaverPin
            | Self::SetExcludedDirs
            | Self::PreflightDecision => OpClass::Admin,
            #[cfg(feature = "embeddings")]
            Self::SetSemantic | Self::SetSemanticModel | Self::DownloadSemanticModel => {
                OpClass::Admin
            }
        }
    }
}

/// One row of a route table: the verb and path exactly as the router
/// registers them, what each kind of caller meets there, and what the route
/// may do.
pub(crate) type RouteRow = (Verb, &'static str, Authority, RouteEffect);

/// One route table.
pub(crate) type RouteTable = &'static [RouteRow];

/// The path of a router's fallback row. Never a routable path: every axum
/// route path starts with `/`.
pub(crate) const FALLBACK: &str = "{fallback}";

/// The concrete verbs a route reaches when it answers every method (an
/// `any()` handler or a mounted service). HEAD is folded into GET, as for
/// a plain GET route.
pub(crate) const EVERY_VERB: [Verb; 8] = [
    Verb::Get,
    Verb::Post,
    Verb::Put,
    Verb::Patch,
    Verb::Delete,
    Verb::Options,
    Verb::Trace,
    Verb::Connect,
];

/// A table whose router issues tickets: one of the two tenant tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TenantTable {
    /// [`WORKSPACE_TENANT`].
    Workspace,
    /// [`TERMINAL_TENANT`].
    Terminal,
}

impl TenantTable {
    /// The table's rows.
    pub(crate) fn rows(self) -> RouteTable {
        match self {
            Self::Workspace => WORKSPACE_TENANT,
            Self::Terminal => TERMINAL_TENANT,
        }
    }
}

/// The row `table` holds for `verb` on `path`, spelled as the router
/// registers it.
pub(crate) fn row(table: RouteTable, verb: Verb, path: &str) -> Option<&'static RouteRow> {
    table
        .iter()
        .find(|(row_verb, row_path, ..)| *row_verb == verb && *row_path == path)
}

/// `method_router` as it is where `table` has a row for `verb` on `path`,
/// and otherwise, in its place, an answer of [`unclassified_route`] to `verb`
/// alone: a route nobody classified serves nothing. The refusal names one
/// method, so two methods of one path that are registered apart and both
/// lack a row merge into the path's method router as their routes would. A
/// method router that names several verbs is passed through once for each,
/// and its handlers are served only where every one of those verbs has a
/// row.
pub(crate) fn checked<S>(
    table: RouteTable,
    verb: Verb,
    path: &str,
    method_router: axum::routing::MethodRouter<S>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    use axum::routing;

    if row(table, verb, path).is_some() {
        return method_router;
    }
    tracing::error!(?verb, path, "route registered with no row in its table");
    match verb {
        Verb::Get => routing::get(unclassified_route),
        #[cfg(test)]
        Verb::Head => routing::head(unclassified_route),
        Verb::Post => routing::post(unclassified_route),
        Verb::Put => routing::put(unclassified_route),
        Verb::Patch => routing::patch(unclassified_route),
        Verb::Delete => routing::delete(unclassified_route),
        Verb::Options => routing::options(unclassified_route),
        Verb::Trace => routing::trace(unclassified_route),
        Verb::Connect => routing::connect(unclassified_route),
        Verb::Any => routing::any(unclassified_route),
    }
}

/// `fallback`, a router of a fallback and nothing else, as it is where
/// `table`'s fallback row states `effect`, and otherwise a fallback that
/// answers [`unclassified_route`]: a fallback nobody classified, or one its
/// table classifies as something else, serves nothing.
pub(crate) fn checked_fallback<S>(
    table: RouteTable,
    effect: RouteEffect,
    fallback: axum::Router<S>,
) -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let stated = row(table, Verb::Any, FALLBACK).map(|row| row.3);
    if stated == Some(effect) {
        return fallback;
    }
    tracing::error!(
        ?stated,
        expected = ?effect,
        "fallback registered with no row of its effect in its table"
    );
    axum::Router::new().fallback(unclassified_route)
}

/// The answer of a route registered with no row in its table.
pub(crate) async fn unclassified_route() -> axum::response::Response {
    crate::error::err(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "unclassified route".into(),
    )
}

use Authority::{AppOwner, Local, NonOwner, Public};
use ExternalKind::{Extension, Pty, Standalone, Vnc};
use RouteEffect::{Control, External, Gated, HostAdmin, Mixed, Read, Static};
use Verb::{Any, Connect, Delete, Get, Options, Patch, Post, Put, Trace};

/// `GET /api/fs/{*path}` on a workspace tenant: the root the query names
/// picks the arm, and a filesystem read is the external download whatever
/// its path.
const WORKSPACE_READ_ARMS: &[Arm] = &[
    Arm(Branch::Workspace, ArmEffect::Gated(OpId::ReadFile)),
    Arm(Branch::Draft, ArmEffect::Pinned(OpId::ReadDraft)),
    Arm(
        Branch::Filesystem,
        ArmEffect::External(ExternalKind::Filesystem),
    ),
];

/// `PUT /api/fs/{*path}` on a workspace tenant.
const WORKSPACE_WRITE_ARMS: &[Arm] = &[
    Arm(Branch::Workspace, ArmEffect::Gated(OpId::WriteFile)),
    Arm(Branch::Draft, ArmEffect::Gated(OpId::DraftWrite)),
];

/// `POST /api/fs/upload` on a workspace tenant: a filesystem destination is
/// classed by where its parent resolves.
const WORKSPACE_UPLOAD_ARMS: &[Arm] = &[
    Arm(Branch::Workspace, ArmEffect::Gated(OpId::UploadFile)),
    Arm(Branch::FsInside, ArmEffect::Gated(OpId::FsCreateUpload)),
    Arm(Branch::FsOtherRoot, ArmEffect::Refuse),
    Arm(
        Branch::FsOutside,
        ArmEffect::External(ExternalKind::Filesystem),
    ),
];

/// `POST /api/attachments` on a workspace tenant.
const ATTACHMENT_ARMS: &[Arm] = &[
    Arm(Branch::Workspace, ArmEffect::Gated(OpId::AttachFile)),
    Arm(Branch::Draft, ArmEffect::Gated(OpId::DraftAttach)),
];

/// `POST /api/open`: one probe of the target picks the arm.
const OPEN_ARMS: &[Arm] = &[
    Arm(Branch::Workspace, ArmEffect::Gated(OpId::OpenPath)),
    Arm(Branch::GraphLink, ArmEffect::Control),
    Arm(Branch::VncUri, ArmEffect::Control),
    Arm(Branch::HostOpen, ArmEffect::Forward),
];

/// `GET /api/fs/{*path}` on a terminal tenant.
const TERMINAL_READ_ARMS: &[Arm] = &[
    Arm(
        Branch::Standalone,
        ArmEffect::External(ExternalKind::Standalone),
    ),
    Arm(Branch::NoFiles, ArmEffect::Refuse),
    Arm(
        Branch::Filesystem,
        ArmEffect::External(ExternalKind::Filesystem),
    ),
];

/// `POST /api/fs/upload` on a terminal tenant.
const TERMINAL_UPLOAD_ARMS: &[Arm] = &[
    Arm(
        Branch::Standalone,
        ArmEffect::External(ExternalKind::Standalone),
    ),
    Arm(
        Branch::Filesystem,
        ArmEffect::External(ExternalKind::Filesystem),
    ),
];

/// The workspace tenant: `workspace_routes` in `path_gate::host`.
pub(crate) static WORKSPACE_TENANT: RouteTable = &[
    // The settings-write lane. `settings_guard` refuses it on a
    // `--no-settings` serve for every caller alike; it never consults who the
    // caller is.
    (Patch, "/api/config", NonOwner, Control),
    (
        Post,
        "/api/storage/reset",
        NonOwner,
        Gated(OpId::StorageReset),
    ),
    (
        Post,
        "/api/index/rebuild",
        NonOwner,
        Gated(OpId::RequestRebuild),
    ),
    #[cfg(feature = "embeddings")]
    (
        Post,
        "/api/index/semantic/enable",
        NonOwner,
        Gated(OpId::SetSemantic),
    ),
    #[cfg(feature = "embeddings")]
    (
        Post,
        "/api/index/semantic/disable",
        NonOwner,
        Gated(OpId::SetSemantic),
    ),
    #[cfg(feature = "embeddings")]
    (
        Post,
        "/api/index/semantic/download",
        NonOwner,
        Gated(OpId::DownloadSemanticModel),
    ),
    #[cfg(feature = "embeddings")]
    (
        Patch,
        "/api/index/semantic/model",
        NonOwner,
        Gated(OpId::SetSemanticModel),
    ),
    (
        Post,
        "/api/index/reports/enable",
        NonOwner,
        Gated(OpId::SetReports),
    ),
    (
        Post,
        "/api/index/reports/disable",
        NonOwner,
        Gated(OpId::SetReports),
    ),
    (
        Patch,
        "/api/screensaver/state",
        NonOwner,
        Gated(OpId::SetScreensaver),
    ),
    (
        Post,
        "/api/screensaver/pin",
        NonOwner,
        Gated(OpId::SetScreensaverPin),
    ),
    (
        Delete,
        "/api/screensaver/pin",
        NonOwner,
        Gated(OpId::ClearScreensaverPin),
    ),
    (Post, "/api/metadata/export", NonOwner, Read),
    (
        Post,
        "/api/metadata/import",
        NonOwner,
        Gated(OpId::MetadataImport),
    ),
    // The open lane: no route layer consults who the caller is.
    (Get, "/api/workspace", NonOwner, Read),
    (Get, "/api/workspace/bootstrap", NonOwner, Read),
    (Get, "/api/cloud-workspaces", NonOwner, Read),
    (Get, "/api/fs", NonOwner, Read),
    (Post, "/api/fs", NonOwner, Gated(OpId::CreatePath)),
    (
        Post,
        "/api/fs/upload",
        NonOwner,
        Mixed(WORKSPACE_UPLOAD_ARMS),
    ),
    (Post, "/api/transfers/cancel", NonOwner, Control),
    (Get, "/api/drafts", NonOwner, Read),
    (Post, "/api/drafts/new", NonOwner, Gated(OpId::DraftCreate)),
    (
        Post,
        "/api/diagrams/new",
        NonOwner,
        Gated(OpId::DiagramCreate),
    ),
    (Post, "/api/drafts/inspect", NonOwner, Read),
    (
        Post,
        "/api/drafts/discard",
        NonOwner,
        Gated(OpId::DraftDiscard),
    ),
    (
        Post,
        "/api/drafts/promote",
        NonOwner,
        Gated(OpId::PromoteDraft),
    ),
    (Post, "/api/drafts/terminal-paths", NonOwner, Read),
    (
        Post,
        "/api/session-conflicts/resolve",
        NonOwner,
        Gated(OpId::ResolveConflict),
    ),
    (Post, "/api/team-config/read", NonOwner, Read),
    (
        Post,
        "/api/team-config/write",
        NonOwner,
        Gated(OpId::WriteTeamConfig),
    ),
    (Post, "/api/survey/reply", NonOwner, Control),
    (Post, "/api/window/reply", NonOwner, Control),
    (Post, "/api/open", NonOwner, Mixed(OPEN_ARMS)),
    (Post, "/api/session/handover/reply", NonOwner, Control),
    (Get, "/api/fs/{*path}", NonOwner, Mixed(WORKSPACE_READ_ARMS)),
    (Delete, "/api/fs/{*path}", NonOwner, Gated(OpId::DeletePath)),
    (
        Put,
        "/api/fs/{*path}",
        NonOwner,
        Mixed(WORKSPACE_WRITE_ARMS),
    ),
    (Post, "/api/move", NonOwner, Gated(OpId::MovePaths)),
    (
        Post,
        "/api/fs/transfer",
        NonOwner,
        Gated(OpId::TransferPaths),
    ),
    (Get, "/api/search/files", NonOwner, Read),
    (Get, "/api/search/content", NonOwner, Read),
    (Post, "/api/search/workspace", NonOwner, Read),
    (Get, "/api/index/status", NonOwner, Read),
    (Get, "/api/indexing/state", NonOwner, Read),
    (Get, "/api/index/excluded-dirs", NonOwner, Read),
    (
        Put,
        "/api/index/excluded-dirs",
        NonOwner,
        Gated(OpId::SetExcludedDirs),
    ),
    (Get, "/api/preflight", NonOwner, Read),
    (
        Post,
        "/api/preflight/decision",
        NonOwner,
        Gated(OpId::PreflightDecision),
    ),
    (Get, "/api/link-targets", NonOwner, Read),
    (Get, "/api/resolve-link", NonOwner, Read),
    (Get, "/api/headings/{*path}", NonOwner, Read),
    (Get, "/api/links", NonOwner, Read),
    (Get, "/api/graph", NonOwner, Read),
    (Get, "/api/graph/languages", NonOwner, Read),
    (Get, "/api/fs-graph", NonOwner, Read),
    (Get, "/api/inspector", NonOwner, Read),
    (Get, "/api/mentions", NonOwner, Read),
    (Get, "/api/backlinks/{*path}", NonOwner, Read),
    (Get, "/api/report/file", NonOwner, Read),
    (Get, "/api/report/prefix", NonOwner, Read),
    (Get, "/api/report/dir", NonOwner, Read),
    (Get, "/api/config", NonOwner, Read),
    (Get, "/api/build-info", NonOwner, Read),
    (Get, "/api/metrics", NonOwner, Read),
    (Get, "/api/extensions", NonOwner, Read),
    (Get, "/api/session", NonOwner, Read),
    (Put, "/api/session", NonOwner, Gated(OpId::SessionPut)),
    (Delete, "/api/session", NonOwner, Gated(OpId::SessionDelete)),
    (Get, "/api/sessions", NonOwner, Read),
    (Post, "/api/session/resume", NonOwner, Control),
    (Get, "/api/windows", NonOwner, Read),
    (Post, "/api/attachments", NonOwner, Mixed(ATTACHMENT_ARMS)),
    (Get, "/api/contacts", NonOwner, Read),
    (
        Post,
        "/api/contacts/import",
        NonOwner,
        Gated(OpId::ImportContacts),
    ),
    (Get, "/api/health", NonOwner, Read),
    (Get, "/api/terminal/ws", NonOwner, External(Pty)),
    (Get, "/api/vnc/ws", NonOwner, External(Vnc)),
    (Get, "/api/doc/ws", NonOwner, Gated(OpId::DocSocket)),
    (Post, "/api/doc/sync", NonOwner, Gated(OpId::DocSync)),
    (Get, "/api/scene/ws", NonOwner, Gated(OpId::SceneSocket)),
    (Get, "/api/terminal/next-name", NonOwner, External(Pty)),
    (Get, "/api/terminal/shells", NonOwner, External(Pty)),
    (Get, "/api/terminals/roster", NonOwner, External(Pty)),
    (Post, "/api/terminals", NonOwner, External(Pty)),
    (Delete, "/api/terminals/{session}", NonOwner, External(Pty)),
    (
        Post,
        "/api/terminals/{session}/restart",
        NonOwner,
        External(Pty),
    ),
    (
        Post,
        "/api/terminals/{session}/broadcast",
        NonOwner,
        External(Pty),
    ),
    (
        Post,
        "/api/terminals/{session}/tmux-request",
        NonOwner,
        External(Pty),
    ),
    (Get, "/ws", NonOwner, Control),
    #[cfg(feature = "embeddings")]
    (Get, "/api/index/semantic/state", NonOwner, Read),
    #[cfg(feature = "embeddings")]
    (Get, "/api/index/semantic/models", NonOwner, Read),
    (Get, "/api/index/reports/state", NonOwner, Read),
    (Get, "/api/screensaver/state", NonOwner, Read),
    (Post, "/api/screensaver/verify", NonOwner, Read),
    // The extension capability proxy answers every verb, and like the rest of
    // a grant no gate on it tells the owner and a grantee apart.
    (
        Get,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Post,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Put,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Patch,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Delete,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Options,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Trace,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Connect,
        "/_chan/extensions/{id}/{capability}/",
        NonOwner,
        External(Extension),
    ),
    (
        Get,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Post,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Put,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Patch,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Delete,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Options,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Trace,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    (
        Connect,
        "/_chan/extensions/{id}/{capability}/{*path}",
        NonOwner,
        External(Extension),
    ),
    // `serve_static`: the SPA shell and its assets.
    (Any, FALLBACK, Public, Static),
];

/// The standalone terminal tenant: `terminal_routes` in `path_gate::host`.
/// No gate on it consults who the caller is, so every caller reaches every
/// route it mounts, the PTY spawn and the transfer lane re-rooted at `/`
/// included.
pub(crate) static TERMINAL_TENANT: RouteTable = &[
    (Get, "/api/terminal/ws", NonOwner, External(Pty)),
    (Get, "/api/vnc/ws", NonOwner, External(Vnc)),
    (Get, "/api/terminal/next-name", NonOwner, External(Pty)),
    (Get, "/api/terminal/shells", NonOwner, External(Pty)),
    (Get, "/api/terminals/roster", NonOwner, External(Pty)),
    (Post, "/api/terminals", NonOwner, External(Pty)),
    (Delete, "/api/terminals/{session}", NonOwner, External(Pty)),
    (
        Post,
        "/api/terminals/{session}/restart",
        NonOwner,
        External(Pty),
    ),
    (
        Post,
        "/api/terminals/{session}/broadcast",
        NonOwner,
        External(Pty),
    ),
    (
        Post,
        "/api/terminals/{session}/tmux-request",
        NonOwner,
        External(Pty),
    ),
    (
        Post,
        "/api/fs/upload",
        NonOwner,
        Mixed(TERMINAL_UPLOAD_ARMS),
    ),
    (Post, "/api/transfers/cancel", NonOwner, Control),
    (Get, "/api/fs/{*path}", NonOwner, Mixed(TERMINAL_READ_ARMS)),
    (Get, "/api/fs/context", NonOwner, External(Standalone)),
    (Get, "/api/fs", NonOwner, External(Standalone)),
    (Post, "/api/fs", NonOwner, External(Standalone)),
    (Put, "/api/fs/{*path}", NonOwner, External(Standalone)),
    (Delete, "/api/fs/{*path}", NonOwner, External(Standalone)),
    (Post, "/api/move", NonOwner, External(Standalone)),
    (Post, "/api/fs/transfer", NonOwner, External(Standalone)),
    (Post, "/api/attachments", NonOwner, External(Standalone)),
    (Post, "/api/drafts/new", NonOwner, External(Standalone)),
    (Post, "/api/diagrams/new", NonOwner, External(Standalone)),
    (Post, "/api/drafts/inspect", NonOwner, External(Standalone)),
    (Post, "/api/drafts/discard", NonOwner, External(Standalone)),
    (Post, "/api/drafts/promote", NonOwner, External(Standalone)),
    (Get, "/api/build-info", NonOwner, Read),
    (Get, "/api/metrics", NonOwner, Read),
    (Get, "/api/health", NonOwner, Read),
    (Get, "/api/config", NonOwner, Read),
    (Patch, "/api/config", NonOwner, Control),
    (Get, "/api/session", NonOwner, Read),
    (Put, "/api/session", NonOwner, Control),
    (Delete, "/api/session", NonOwner, Control),
    (Get, "/api/sessions", NonOwner, Read),
    (Post, "/api/session/resume", NonOwner, Control),
    (Get, "/api/windows", NonOwner, Read),
    (Post, "/api/window/reply", NonOwner, Control),
    (Post, "/api/survey/reply", NonOwner, Control),
    (Post, "/api/session/handover/reply", NonOwner, Control),
    (Get, "/ws", NonOwner, Control),
    // `serve_static`: the SPA shell and its assets.
    (Any, FALLBACK, Public, Static),
];

/// The launcher root: `routes::library::launcher_router`. No gate on it
/// consults the caller except `require_owner_app` on the reverse-tunnel
/// legs. That gate classifies the leg caller, not who sent the window-addressed
/// trigger; a grantee reaches every other route the owner does.
pub(crate) static LAUNCHER: RouteTable = &[
    // The serving process's readings, by the handler the tenants mount.
    (Get, "/api/metrics", NonOwner, Read),
    (Get, "/api/library/windows", NonOwner, HostAdmin),
    (Post, "/api/library/windows", NonOwner, HostAdmin),
    (Get, "/api/library/windows/watch", NonOwner, HostAdmin),
    (
        Delete,
        "/api/library/windows/{window_id}",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/open",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/hide",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/windows/{window_id}/live-terminals",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/close",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/native-terminal",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/terminal-exit",
        NonOwner,
        HostAdmin,
    ),
    (
        Put,
        "/api/library/windows/{window_id}/label",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/visibility",
        NonOwner,
        HostAdmin,
    ),
    (Get, "/api/library/tmux", NonOwner, HostAdmin),
    (
        Post,
        "/api/library/tmux/{connection}/request",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/connect",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/disconnect",
        NonOwner,
        HostAdmin,
    ),
    (
        Put,
        "/api/library/devservers/{id}/native-trust",
        NonOwner,
        HostAdmin,
    ),
    (
        Delete,
        "/api/library/devservers/{id}/native-trust",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/terminal",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/open",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/on",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/off",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/forget",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/gateways/{id}/connect",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/gateways/{id}/disconnect",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/gateways/{id}/wireguard-key",
        NonOwner,
        HostAdmin,
    ),
    (Post, "/api/library/fs/pick-folder", NonOwner, HostAdmin),
    // A gateway leg is admitted only for the owner's desktop or phone
    // session; a local caller holding the launcher bearer is admitted too. This classifies the
    // leg caller, not who sent the window-addressed trigger.
    (Get, "/api/library/tunnel/control", AppOwner, HostAdmin),
    (Get, "/api/library/tunnel/conn", AppOwner, HostAdmin),
    (Get, "/api/library/tunnel/state", AppOwner, HostAdmin),
    (Get, "/api/library/workspaces", NonOwner, HostAdmin),
    (Post, "/api/library/workspaces", NonOwner, HostAdmin),
    (Post, "/api/library/workspaces/{id}/on", NonOwner, HostAdmin),
    (
        Post,
        "/api/library/workspaces/{id}/off",
        NonOwner,
        HostAdmin,
    ),
    (Delete, "/api/library/workspaces/{id}", NonOwner, HostAdmin),
    (Get, "/api/library/local-color", NonOwner, HostAdmin),
    (Put, "/api/library/local-color", NonOwner, HostAdmin),
    (Get, "/api/library/local-color/watch", NonOwner, HostAdmin),
    (Get, "/api/library/local-theme", NonOwner, HostAdmin),
    (Put, "/api/library/local-theme", NonOwner, HostAdmin),
    (Get, "/api/library/local-theme/watch", NonOwner, HostAdmin),
    // Every use of a command capability is authorized by the capability, and
    // a grantee's mint yields the same capability the owner's does.
    (
        Post,
        "/api/library/command-capabilities",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/command-capabilities/{capability}",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/command-capabilities/{capability}/actions",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/command-capabilities/{capability}/windows/{window_id}/launch",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/command-capabilities/{capability}/windows/{window_id}/live-terminals",
        NonOwner,
        HostAdmin,
    ),
    (Get, "/api/library/gateways", NonOwner, HostAdmin),
    (Post, "/api/library/gateways", NonOwner, HostAdmin),
    (Put, "/api/library/gateways/{id}", NonOwner, HostAdmin),
    (Delete, "/api/library/gateways/{id}", NonOwner, HostAdmin),
    (Get, "/api/library/devservers", NonOwner, HostAdmin),
    (Post, "/api/library/devservers", NonOwner, HostAdmin),
    (Put, "/api/library/devservers/{id}", NonOwner, HostAdmin),
    (Delete, "/api/library/devservers/{id}", NonOwner, HostAdmin),
    // `serve_launcher`: the launcher SPA shell, with the router's own surface
    // for every caller.
    (Any, FALLBACK, Public, Static),
];

/// The phone's launcher root: `routes::library::installed_phone_launcher_router`.
/// It mounts what [`LAUNCHER`] mounts without the reverse-tunnel legs, a
/// phone holding no listener a leg could attach to, and adds the listener
/// proof a probe of the loopback listener asks for. Its window mint and its
/// local workspace routes keep their rows and answer a refusal: a phone
/// serves no local workspace.
pub(crate) static PHONE_LAUNCHER: RouteTable = &[
    // The serving process's readings, by the handler the tenants mount.
    (Get, "/api/metrics", NonOwner, Read),
    (Get, "/api/library/windows", NonOwner, HostAdmin),
    (Post, "/api/library/windows", NonOwner, HostAdmin),
    (Get, "/api/library/windows/watch", NonOwner, HostAdmin),
    (
        Delete,
        "/api/library/windows/{window_id}",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/open",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/hide",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/windows/{window_id}/live-terminals",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/close",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/native-terminal",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/terminal-exit",
        NonOwner,
        HostAdmin,
    ),
    (
        Put,
        "/api/library/windows/{window_id}/label",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/windows/{window_id}/visibility",
        NonOwner,
        HostAdmin,
    ),
    (Get, "/api/library/tmux", NonOwner, HostAdmin),
    (
        Post,
        "/api/library/tmux/{connection}/request",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/connect",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/disconnect",
        NonOwner,
        HostAdmin,
    ),
    (
        Put,
        "/api/library/devservers/{id}/native-trust",
        NonOwner,
        HostAdmin,
    ),
    (
        Delete,
        "/api/library/devservers/{id}/native-trust",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/terminal",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/open",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/on",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/off",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/devservers/{id}/workspaces/forget",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/gateways/{id}/connect",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/gateways/{id}/disconnect",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/gateways/{id}/wireguard-key",
        NonOwner,
        HostAdmin,
    ),
    (Post, "/api/library/fs/pick-folder", NonOwner, HostAdmin),
    (Get, "/api/library/workspaces", NonOwner, HostAdmin),
    (Post, "/api/library/workspaces", NonOwner, HostAdmin),
    (Post, "/api/library/workspaces/{id}/on", NonOwner, HostAdmin),
    (
        Post,
        "/api/library/workspaces/{id}/off",
        NonOwner,
        HostAdmin,
    ),
    (Delete, "/api/library/workspaces/{id}", NonOwner, HostAdmin),
    (Get, "/api/library/local-color", NonOwner, HostAdmin),
    (Put, "/api/library/local-color", NonOwner, HostAdmin),
    (Get, "/api/library/local-color/watch", NonOwner, HostAdmin),
    (Get, "/api/library/local-theme", NonOwner, HostAdmin),
    (Put, "/api/library/local-theme", NonOwner, HostAdmin),
    (Get, "/api/library/local-theme/watch", NonOwner, HostAdmin),
    // Every use of a command capability is authorized by the capability, and
    // a grantee's mint yields the same capability the owner's does.
    (
        Post,
        "/api/library/command-capabilities",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/command-capabilities/{capability}",
        NonOwner,
        HostAdmin,
    ),
    (
        Post,
        "/api/library/command-capabilities/{capability}/actions",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/command-capabilities/{capability}/windows/{window_id}/launch",
        NonOwner,
        HostAdmin,
    ),
    (
        Get,
        "/api/library/command-capabilities/{capability}/windows/{window_id}/live-terminals",
        NonOwner,
        HostAdmin,
    ),
    (Get, "/api/library/gateways", NonOwner, HostAdmin),
    (Post, "/api/library/gateways", NonOwner, HostAdmin),
    (Put, "/api/library/gateways/{id}", NonOwner, HostAdmin),
    (Delete, "/api/library/gateways/{id}", NonOwner, HostAdmin),
    (Get, "/api/library/devservers", NonOwner, HostAdmin),
    (Post, "/api/library/devservers", NonOwner, HostAdmin),
    (Put, "/api/library/devservers/{id}", NonOwner, HostAdmin),
    (Delete, "/api/library/devservers/{id}", NonOwner, HostAdmin),
    // Answered with no bearer: the proof is a MAC over the probe's own
    // nonce, under a key apart from the launcher bearer.
    (Post, "/_chan/mobile/listener-proof", Public, HostAdmin),
    // `serve_phone_launcher`: the phone's launcher shell.
    (Any, FALLBACK, Public, Static),
];

/// The devserver root: `build_devserver_app` in `devserver.rs`.
pub(crate) static DEVSERVER: RouteTable = &[
    (Get, "/api/devserver/info", Public, Read),
    (Get, "/api/health", Public, Read),
    (Get, "/api/devserver/workspaces", Local, HostAdmin),
    (Post, "/api/devserver/workspaces", Local, HostAdmin),
    (
        Delete,
        "/api/devserver/workspaces/{*prefix}",
        Local,
        HostAdmin,
    ),
    (
        Post,
        "/api/devserver/workspaces/{*prefix}",
        Local,
        HostAdmin,
    ),
    (Post, "/api/devserver/rotate-token", Local, HostAdmin),
    (
        Post,
        "/api/devserver/terminal-sessions/drain",
        Local,
        HostAdmin,
    ),
    (Post, "/api/devserver/shutdown", Local, HostAdmin),
    // `host_dispatch`: routes a request to the mounted tenant that owns its
    // prefix, or to the launcher root, each of which has its own table.
    (Any, FALLBACK, Public, HostAdmin),
];

#[cfg(test)]
pub(crate) mod test_support {
    //! Walk an assembled axum `Router` and hold it to a [`RouteTable`].

    use std::collections::BTreeSet;

    use super::{Authority, RouteEffect, RouteRow, RouteTable, Verb, EVERY_VERB, FALLBACK};

    const FORMAT: &str = "axum's Router Debug output no longer has the shape this walker reads; \
                          the enumeration must be rewritten against the new axum version, not skipped";

    /// Every `(verb, path)` the router mounts, plus `(Any, FALLBACK)` when it
    /// carries a fallback of its own.
    ///
    /// axum 0.8 exposes no public route listing, so this reads the router's
    /// `Debug` output: the path router's `RouteId -> endpoint` map, whose
    /// method endpoints print each verb as set or `None`, and its
    /// `RouteId -> path` map. The format is not a stability promise, so any
    /// deviation panics rather than yielding a partial set.
    ///
    /// A method router that names verbs counts only those. Its fallback, when
    /// it has its own, is taken for the crate's 405 answer, which the text
    /// cannot tell from any other fallback, so
    /// [`assert_uncounted_verbs_refused`] sends every verb not counted, and
    /// HEAD where GET is not counted, to the assembled routers and fails on any
    /// answer other than that 405. A method
    /// router that names no verb is an `any()` handler and counts every verb.
    pub(crate) fn mounted_routes<S>(router: &axum::Router<S>) -> BTreeSet<(Verb, String)> {
        let text = format!("{router:?}");
        let body = text
            .strip_prefix("Router { path_router: PathRouter { routes: {")
            .unwrap_or_else(|| panic!("{FORMAT}: {text:.200}"));
        let (routes, rest) = body
            .split_once("}, node: Node { paths: {")
            .unwrap_or_else(|| panic!("{FORMAT}: no node paths"));

        let mut verbs_by_id = std::collections::BTreeMap::new();
        for entry in routes.split("RouteId(").skip(1) {
            let (id, endpoint) = entry
                .split_once("): ")
                .unwrap_or_else(|| panic!("{FORMAT}: route entry {entry:.80}"));
            let id: u32 = id.parse().unwrap_or_else(|_| panic!("{FORMAT}: id {id}"));
            verbs_by_id.insert(id, endpoint_verbs(endpoint));
        }
        if !routes.trim().is_empty() && verbs_by_id.is_empty() {
            panic!("{FORMAT}: routes present but none parsed");
        }

        let (paths_by_id, rest) = parse_paths(rest);
        let fallback = match rest.rsplit_once(", default_fallback: ") {
            Some((_, tail)) if tail.starts_with("false") => true,
            Some((_, tail)) if tail.starts_with("true") => false,
            _ => panic!("{FORMAT}: no default_fallback flag"),
        };

        let ids: BTreeSet<_> = verbs_by_id.keys().copied().collect();
        let path_ids: BTreeSet<_> = paths_by_id.keys().copied().collect();
        assert_eq!(ids, path_ids, "{FORMAT}: route ids and path ids differ");

        let mut mounted = BTreeSet::new();
        for (id, verbs) in verbs_by_id {
            for verb in verbs {
                mounted.insert((verb, paths_by_id[&id].clone()));
            }
        }
        if fallback {
            mounted.insert((Verb::Any, FALLBACK.to_string()));
        }
        mounted
    }

    fn endpoint_verbs(endpoint: &str) -> Vec<Verb> {
        if endpoint.starts_with("Route(") {
            return EVERY_VERB.to_vec();
        }
        let fields = endpoint
            .strip_prefix("MethodRouter(MethodRouter { ")
            .unwrap_or_else(|| panic!("{FORMAT}: endpoint {endpoint:.80}"));
        let field = |name: &str| -> &str {
            let (_, tail) = fields
                .split_once(&format!("{name}: "))
                .unwrap_or_else(|| panic!("{FORMAT}: no `{name}` in {fields:.120}"));
            tail.split([',', ' ']).next().unwrap_or_default()
        };
        let named = [
            ("get", Verb::Get),
            ("head", Verb::Head),
            ("delete", Verb::Delete),
            ("options", Verb::Options),
            ("patch", Verb::Patch),
            ("post", Verb::Post),
            ("put", Verb::Put),
            ("trace", Verb::Trace),
            ("connect", Verb::Connect),
        ];
        let verbs: Vec<Verb> = named
            .into_iter()
            .filter(|(name, _)| match field(name) {
                "None" => false,
                "Route" | "BoxedHandler" => true,
                other => panic!("{FORMAT}: `{name}: {other}`"),
            })
            .map(|(_, verb)| verb)
            .collect();
        if verbs.is_empty() {
            assert!(
                !field("fallback").starts_with("Default("),
                "{FORMAT}: a method router with no verb"
            );
            return EVERY_VERB.to_vec();
        }
        verbs
    }

    /// Parse `RouteId(N): "path", ...}` up to the map's closing brace,
    /// honoring string escapes, and return the text after it.
    fn parse_paths(text: &str) -> (std::collections::BTreeMap<u32, String>, &str) {
        let mut paths = std::collections::BTreeMap::new();
        let mut rest = text;
        loop {
            if let Some(tail) = rest.strip_prefix('}') {
                return (paths, tail);
            }
            let tail = rest.strip_prefix(", ").unwrap_or(rest);
            let tail = tail
                .strip_prefix("RouteId(")
                .unwrap_or_else(|| panic!("{FORMAT}: path entry {tail:.80}"));
            let (id, tail) = tail
                .split_once("): \"")
                .unwrap_or_else(|| panic!("{FORMAT}: path id {tail:.80}"));
            let id: u32 = id.parse().unwrap_or_else(|_| panic!("{FORMAT}: id {id}"));
            let mut path = String::new();
            let mut chars = tail.char_indices();
            let end = loop {
                match chars.next() {
                    Some((i, '"')) => break i,
                    Some((_, '\\')) => match chars.next() {
                        Some((_, escaped)) => path.push(escaped),
                        None => panic!("{FORMAT}: dangling escape"),
                    },
                    Some((_, c)) => path.push(c),
                    None => panic!("{FORMAT}: unterminated path"),
                }
            };
            paths.insert(id, path);
            rest = &tail[end + 1..];
        }
    }

    /// `table` without its fallback row: what a test registers a router
    /// against to see what a fallback with no row serves. A table lives as
    /// long as the process, so the copy is leaked.
    pub(crate) fn without_fallback(table: RouteTable) -> RouteTable {
        let rows: Vec<RouteRow> = table
            .iter()
            .copied()
            .filter(|(verb, ..)| *verb != Verb::Any)
            .collect();
        assert_eq!(rows.len() + 1, table.len(), "one fallback row to leave out");
        rows.leak()
    }

    /// `table` with its fallback row restated as `effect`, leaked as
    /// [`without_fallback`] leaks its copy.
    pub(crate) fn with_fallback_effect(table: RouteTable, effect: RouteEffect) -> RouteTable {
        let rows: Vec<RouteRow> = table
            .iter()
            .map(|&(verb, path, authority, stated)| {
                let stated = if verb == Verb::Any { effect } else { stated };
                (verb, path, authority, stated)
            })
            .collect();
        assert_ne!(rows, table, "a fallback row to restate");
        rows.leak()
    }

    /// Fail unless `table` has exactly one row for every route `router`
    /// mounts and no row for a route it does not.
    pub(crate) fn assert_table_matches<S>(name: &str, router: &axum::Router<S>, table: RouteTable) {
        let mounted = mounted_routes(router);
        let mut declared = BTreeSet::new();
        let mut duplicated = Vec::new();
        for &(verb, path, ..) in table {
            if !declared.insert((verb, path.to_string())) {
                duplicated.push(format!("{verb:?} {path}"));
            }
        }
        let unclassified: Vec<String> = mounted
            .difference(&declared)
            .map(|(verb, path)| format!("{verb:?} {path}"))
            .collect();
        let stale: Vec<String> = declared
            .difference(&mounted)
            .map(|(verb, path)| format!("{verb:?} {path}"))
            .collect();
        assert!(
            unclassified.is_empty() && stale.is_empty() && duplicated.is_empty(),
            "the {name} route table does not match the router it describes\n\
             mounted but unclassified (add a row declaring what each caller may do): {unclassified:#?}\n\
             declared but not mounted (drop the row): {stale:#?}\n\
             declared twice: {duplicated:#?}"
        );
    }

    /// Fail unless `table` states exactly the effect `fixture` names for
    /// every row, and names no row the fixture lacks. The fixture is written
    /// by hand, apart from the table, so a relabeled effect or a swapped arm
    /// fails here whichever of the two it was made in.
    pub(crate) fn assert_effects_match(
        name: &str,
        table: RouteTable,
        fixture: &std::collections::BTreeMap<(Verb, &'static str), super::RouteEffect>,
    ) {
        assert!(!fixture.is_empty(), "the {name} effect fixture is empty");
        let mut stated = std::collections::BTreeMap::new();
        for &(verb, path, _, effect) in table {
            assert!(
                stated.insert((verb, path), effect).is_none(),
                "the {name} route table names {verb:?} {path} twice"
            );
        }
        let relabeled: Vec<String> = fixture
            .iter()
            .filter_map(|(key, expected)| match stated.get(key) {
                Some(effect) if effect == expected => None,
                Some(effect) => Some(format!(
                    "{:?} {}: the table states {effect:?}, the fixture {expected:?}",
                    key.0, key.1
                )),
                None => Some(format!(
                    "{:?} {}: in the fixture and not in the table",
                    key.0, key.1
                )),
            })
            .collect();
        let unnamed: Vec<String> = stated
            .keys()
            .filter(|key| !fixture.contains_key(key))
            .map(|(verb, path)| format!("{verb:?} {path}"))
            .collect();
        assert!(
            relabeled.is_empty() && unnamed.is_empty(),
            "the {name} route table's effects differ from their fixture\n\
             differing rows: {relabeled:#?}\n\
             rows the fixture does not name: {unnamed:#?}"
        );
    }

    /// The kinds of caller [`Authority`] is written against, as the probe
    /// and the grant tests drive them.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Caller {
        /// No `TunnelOrigin`: the loopback bind.
        Local,
        /// A verified assertion whose subject is the devserver's owner, on a
        /// session minted for the desktop app.
        DesktopOwner,
        /// A verified assertion whose subject is the devserver's owner, on a
        /// session minted for a phone app.
        MobileOwner,
        /// A verified assertion whose subject is the devserver's owner, on a
        /// session minted for a browser.
        BrowserOwner,
        /// A verified assertion with a subject that is not the owner's, on a
        /// session minted for the desktop app: a desktop session is the most a
        /// grantee can hold, so a route this caller is refused is refused to
        /// every grantee.
        Grantee,
    }

    impl Caller {
        pub(crate) const ALL: [Caller; 5] = [
            Caller::Local,
            Caller::DesktopOwner,
            Caller::MobileOwner,
            Caller::BrowserOwner,
            Caller::Grantee,
        ];

        /// The owner's user id, shared with the devserver tests' signed
        /// assertions.
        pub(crate) const OWNER_ID: &str = "11111111-1111-4111-8111-111111111111";
        /// A grantee's user id: a real subject that is not the owner's.
        pub(crate) const GRANTEE_ID: &str = "22222222-2222-4222-8222-222222222222";

        /// The `TunnelOrigin` a request from this caller carries.
        pub(crate) fn origin(self) -> Option<crate::TunnelOrigin> {
            use chan_tunnel_proto::gateway_assertion::ClientType;
            let verified = |sub: &str, client| crate::TunnelOrigin {
                caller: chan_tunnel_proto::gateway_assertion::Claims {
                    sub: sub.to_string(),
                    owner_user_id: Self::OWNER_ID.to_string(),
                    aud: "owner--probe.p1.proxy.example".to_string(),
                    drv: "probe".to_string(),
                    client,
                    iat: 0,
                    exp: 0,
                },
            };
            match self {
                Caller::Local => None,
                Caller::DesktopOwner => Some(verified(Self::OWNER_ID, ClientType::Desktop)),
                Caller::MobileOwner => Some(verified(Self::OWNER_ID, ClientType::Mobile)),
                Caller::BrowserOwner => Some(verified(Self::OWNER_ID, ClientType::Browser)),
                Caller::Grantee => Some(verified(Self::GRANTEE_ID, ClientType::Desktop)),
            }
        }

        /// Stamp this caller on a request. A tunnel caller carries its
        /// `TunnelOrigin` and never a bearer, because the gateway strips
        /// client credentials; a local caller carries `bearer` when the
        /// router asks for one.
        pub(crate) fn stamp(
            self,
            builder: axum::http::request::Builder,
            bearer: Option<&str>,
        ) -> axum::http::request::Builder {
            match (self.origin(), bearer) {
                (Some(origin), _) => builder.extension(origin),
                (None, Some(bearer)) => builder.header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {bearer}"),
                ),
                (None, None) => builder,
            }
        }
    }

    /// The tail every caller refusal in chan-server shares.
    const ROLE_REFUSAL: &str = "for this gateway role";

    /// The head every bearer refusal in chan-server shares: the tenant's
    /// `auth_middleware`, the launcher and surface bearers, and the devserver
    /// management bearer.
    const BEARER_REFUSAL: &str = "missing or invalid";

    /// What a probe request must meet.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Outcome {
        /// Past every bearer and caller gate to a routed handler.
        Reach,
        /// A 403 whose body ends in [`ROLE_REFUSAL`].
        Refused,
        /// A 401 whose body starts with [`BEARER_REFUSAL`].
        NoBearer,
    }

    fn expected(authority: Authority, caller: Caller) -> Outcome {
        match authority {
            Authority::Public | Authority::NonOwner => Outcome::Reach,
            Authority::AppOwner
                if matches!(
                    caller,
                    Caller::Local | Caller::DesktopOwner | Caller::MobileOwner
                ) =>
            {
                Outcome::Reach
            }
            Authority::AppOwner => Outcome::Refused,
            Authority::Local if caller == Caller::Local => Outcome::Reach,
            Authority::Local => Outcome::NoBearer,
        }
    }

    /// Send every row of `table` through `router` once as each [`Caller`] and
    /// fail on each answer that contradicts the row's authority.
    ///
    /// `local_bearer` is what the router asks of a local caller, read per
    /// request because a `Local` row may rotate it. The tenant states the
    /// tests pass carry a bearer too, so a tunnel caller the bearer lane
    /// stopped admitting would answer a bearer refusal here rather than slip
    /// past a tokenless no-op.
    ///
    /// Captures are filled with a placeholder and every body is malformed
    /// JSON, so a request that reaches a handler stops at the handler's own
    /// validation or at a missing workspace rather than acting. What is under
    /// test is only whether a bearer or caller gate answered first.
    pub(crate) async fn assert_callers_meet_table(
        name: &str,
        router: axum::Router,
        table: RouteTable,
        local_bearer: Option<crate::routes::LauncherBearer>,
    ) {
        use axum::http::StatusCode;
        use tower::ServiceExt;

        let mut contradictions = Vec::new();
        for &(verb, path, authority, _) in table {
            if verb == Verb::Any {
                continue;
            }
            for caller in Caller::ALL {
                let bearer = local_bearer
                    .as_ref()
                    .map(|cell| cell.read().unwrap_or_else(|e| e.into_inner()).clone());
                let request = caller
                    .stamp(
                        axum::http::Request::builder()
                            .method(method(verb))
                            .uri(fill_captures(path))
                            .header(axum::http::header::CONTENT_TYPE, "application/json"),
                        bearer.as_deref(),
                    )
                    .body(axum::body::Body::from("{"))
                    .expect("probe request");
                let response = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    router.clone().oneshot(request),
                )
                .await
                .unwrap_or_else(|_| panic!("{verb:?} {path} did not answer {caller:?}"))
                .expect("infallible router");
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default();
                let json = serde_json::from_str::<serde_json::Value>(&body).ok();
                let message = json
                    .as_ref()
                    .and_then(|value| value["error"].as_str())
                    .unwrap_or(&body);
                let refused = status == StatusCode::FORBIDDEN && message.ends_with(ROLE_REFUSAL);
                let no_bearer =
                    status == StatusCode::UNAUTHORIZED && message.starts_with(BEARER_REFUSAL);
                let met = match expected(authority, caller) {
                    Outcome::Reach => {
                        !refused && !no_bearer && status != StatusCode::METHOD_NOT_ALLOWED
                    }
                    Outcome::Refused => refused,
                    Outcome::NoBearer => no_bearer,
                };
                if !met {
                    contradictions.push(format!(
                        "{verb:?} {path} is declared {authority:?}; {caller:?} got {status} {body:.120}"
                    ));
                }
            }
        }
        assert!(
            contradictions.is_empty(),
            "the {name} router does not enforce its route table: {contradictions:#?}"
        );
    }

    /// Send each verb [`mounted_routes`] did not count for a route of
    /// `router` once, and HEAD where GET is not counted, as a local caller with
    /// the router's bearer, and fail unless every answer is 405 with an `Allow`
    /// header and the envelope's "method not allowed", whose body a HEAD
    /// answer leaves out. This is what holds the walker to its reading of a
    /// method router's own fallback as the crate's 405 answer.
    ///
    /// Captures are filled with a placeholder: the method is refused before
    /// any extractor runs.
    pub(crate) async fn assert_uncounted_verbs_refused(
        name: &str,
        router: axum::Router,
        local_bearer: Option<crate::routes::LauncherBearer>,
    ) {
        use axum::http::{header, StatusCode};
        use tower::ServiceExt;

        let mut counted = std::collections::BTreeMap::<String, BTreeSet<Verb>>::new();
        for (verb, path) in mounted_routes(&router) {
            if verb != Verb::Any {
                counted.entry(path).or_default().insert(verb);
            }
        }
        let expected = serde_json::json!({"error": "method not allowed"}).to_string();
        let mut sent = 0;
        let mut contradictions = Vec::new();
        for (path, verbs) in &counted {
            let head = (!verbs.contains(&Verb::Get)).then_some(Verb::Head);
            let uncounted = EVERY_VERB.into_iter().filter(|verb| !verbs.contains(verb));
            for verb in uncounted.chain(head) {
                let bearer = local_bearer
                    .as_ref()
                    .map(|cell| cell.read().unwrap_or_else(|e| e.into_inner()).clone());
                let request = Caller::Local
                    .stamp(
                        axum::http::Request::builder()
                            .method(method(verb))
                            .uri(fill_captures(path)),
                        bearer.as_deref(),
                    )
                    .body(axum::body::Body::empty())
                    .expect("probe request");
                let response = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    router.clone().oneshot(request),
                )
                .await
                .unwrap_or_else(|_| panic!("{verb:?} {path} did not answer"))
                .expect("infallible router");
                sent += 1;
                let status = response.status();
                let allow = response
                    .headers()
                    .get(header::ALLOW)
                    .is_some_and(|value| !value.is_empty());
                let json = response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .is_some_and(|value| value == "application/json");
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default();
                let expected = if verb == Verb::Head {
                    ""
                } else {
                    expected.as_str()
                };
                if status != StatusCode::METHOD_NOT_ALLOWED || !allow || !json || body != expected {
                    contradictions.push(format!(
                        "{verb:?} {path} answered {status} allow={allow} json={json} {body:.120}"
                    ));
                }
            }
        }
        eprintln!(
            "uncounted-verbs\t{name}\t{} routes\t{sent} requests",
            counted.len()
        );
        assert!(sent > 0, "the {name} router has no uncounted verb to send");
        assert!(
            contradictions.is_empty(),
            "the {name} router answers a verb the walker did not count with something other than its 405: {contradictions:#?}"
        );
    }

    /// The answer of a route that upgrades to a WebSocket before any other
    /// extractor, to a request that is not an upgrade: the upgrade extractor's
    /// fixed text, which the browser's WebSocket API never shows.
    const NOT_AN_UPGRADE: (u16, &str) = (400, "Connection header did not include 'upgrade'");

    /// One byte over the framework's default body limit.
    const OVER_DEFAULT_LIMIT: usize = 2 * 1024 * 1024 + 1;

    /// Send every row of `table` through `router` as a local caller with the
    /// router's bearer, in each shape a framework extractor refuses: a JSON
    /// body no route's body type takes, the same body with no content type, a
    /// body over the default limit, and, for a row with a capture, a capture
    /// that is not UTF-8 once decoded. Fail on any 4xx or 5xx answer outside
    /// the refusal envelope.
    ///
    /// `upgrades` names the rows that answer [`NOT_AN_UPGRADE`] to each of the
    /// three bodied shapes. They are counted apart, and exactly: that text
    /// from any other row, or any other answer from these, fails.
    ///
    /// The statuses 400, 413, 415 and 422 must each be seen in the envelope,
    /// so the walk cannot pass by provoking nothing. Captures are a
    /// placeholder or undecodable and no body is one a route takes, so a
    /// request that reaches a handler stops at its own validation.
    pub(crate) async fn assert_framework_refusals_enveloped(
        name: &str,
        router: axum::Router,
        table: RouteTable,
        local_bearer: Option<crate::routes::LauncherBearer>,
        upgrades: &[&str],
    ) {
        use axum::http::header;
        use tower::ServiceExt;

        let over_the_limit = axum::body::Bytes::from(vec![b' '; OVER_DEFAULT_LIMIT]);
        let mut rows = 0;
        let mut sent = 0;
        let mut enveloped = std::collections::BTreeMap::<u16, usize>::new();
        let mut not_an_upgrade = 0;
        let mut contradictions = Vec::new();
        for &(verb, path, ..) in table {
            if verb == Verb::Any {
                continue;
            }
            rows += 1;
            let undecodable = path
                .contains('{')
                .then(|| fill_captures(path).replace("probe", "%FF"));
            let shapes = [
                ("wrong JSON", fill_captures(path), true, "7".into()),
                ("no content type", fill_captures(path), false, "7".into()),
                (
                    "over the limit",
                    fill_captures(path),
                    true,
                    over_the_limit.clone(),
                ),
            ]
            .into_iter()
            .chain(undecodable.map(|uri| ("undecodable capture", uri, true, "7".into())));
            for (shape, uri, json, body) in shapes {
                let body: axum::body::Bytes = body;
                let bearer = local_bearer
                    .as_ref()
                    .map(|cell| cell.read().unwrap_or_else(|e| e.into_inner()).clone());
                let mut builder = axum::http::Request::builder().method(method(verb)).uri(uri);
                if json {
                    builder = builder.header(header::CONTENT_TYPE, "application/json");
                }
                let request = Caller::Local
                    .stamp(builder, bearer.as_deref())
                    .body(axum::body::Body::from(body))
                    .expect("probe request");
                let response = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    router.clone().oneshot(request),
                )
                .await
                .unwrap_or_else(|_| panic!("{verb:?} {path} did not answer ({shape})"))
                .expect("infallible router");
                sent += 1;
                let status = response.status();
                if !(status.is_client_error() || status.is_server_error()) {
                    continue;
                }
                let content_type = response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default();
                if upgrades.contains(&path)
                    && shape != "undecodable capture"
                    && (status.as_u16(), body.as_str()) == NOT_AN_UPGRADE
                {
                    not_an_upgrade += 1;
                    continue;
                }
                let sentence = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .filter(|_| content_type == "application/json")
                    .is_some_and(|value| value["error"].as_str().is_some_and(|s| !s.is_empty()));
                if sentence {
                    *enveloped.entry(status.as_u16()).or_default() += 1;
                } else {
                    contradictions.push(format!(
                        "{verb:?} {path} ({shape}) answered {status} {content_type:?} {body:.120}"
                    ));
                }
            }
        }
        eprintln!(
            "framework-refusals\t{name}\t{rows} rows\t{sent} requests\tenveloped {enveloped:?}\tnot an upgrade {not_an_upgrade}"
        );
        assert!(
            contradictions.is_empty(),
            "the {name} router answers a refusal outside the envelope: {contradictions:#?}"
        );
        assert!(
            rows > 0 && sent >= 3 * rows,
            "the {name} walk sent {sent} requests over {rows} rows"
        );
        assert_eq!(
            not_an_upgrade,
            3 * upgrades.len(),
            "each of {upgrades:?} answers the upgrade extractor's text to each bodied shape"
        );
        for status in [400, 413, 415, 422] {
            assert!(
                enveloped.contains_key(&status),
                "the {name} walk provoked no {status} in the envelope: {enveloped:?}"
            );
        }
    }

    /// A request for `verb` on `path`, each capture filled with a
    /// placeholder, for a caller to stamp and give a body.
    pub(crate) fn probe(verb: Verb, path: &str) -> axum::http::request::Builder {
        axum::http::Request::builder()
            .method(method(verb))
            .uri(fill_captures(path))
    }

    fn method(verb: Verb) -> axum::http::Method {
        use axum::http::Method;
        match verb {
            Verb::Get => Method::GET,
            Verb::Head => Method::HEAD,
            Verb::Post => Method::POST,
            Verb::Put => Method::PUT,
            Verb::Patch => Method::PATCH,
            Verb::Delete => Method::DELETE,
            Verb::Options => Method::OPTIONS,
            Verb::Trace => Method::TRACE,
            Verb::Connect => Method::CONNECT,
            Verb::Any => unreachable!("a fallback row is not a request"),
        }
    }

    /// Replace every `{capture}` and `{*capture}` segment with a placeholder.
    fn fill_captures(path: &str) -> String {
        let mut filled = String::new();
        let mut in_capture = false;
        for c in path.chars() {
            match c {
                '{' => {
                    in_capture = true;
                    filled.push_str("probe");
                }
                '}' => in_capture = false,
                c if !in_capture => filled.push(c),
                _ => {}
            }
        }
        filled
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::convert::Infallible;
    use std::sync::{Arc, OnceLock};

    use axum::body::Body;
    use axum::http::{Request, Response};
    use axum::routing::{any, get, patch, post, put};
    use axum::Router;

    use super::test_support::{
        assert_callers_meet_table, assert_effects_match, assert_framework_refusals_enveloped,
        assert_table_matches, assert_uncounted_verbs_refused, mounted_routes,
    };
    use super::{
        Arm, ArmEffect, Branch, ExternalKind, OpClass, OpId, RouteEffect, RouteTable, Verb,
        DEVSERVER, FALLBACK, LAUNCHER, PHONE_LAUNCHER, TERMINAL_TENANT, WORKSPACE_TENANT,
    };

    #[test]
    fn the_table_checks_fail_on_an_empty_fixture_and_on_a_missing_duplicate_stale_or_unnamed_key() {
        use super::{Authority, RouteRow};
        use std::collections::BTreeMap;
        use std::panic::catch_unwind;

        const READ: RouteRow = (Verb::Get, "/read", Authority::NonOwner, RouteEffect::Read);
        const EXTRA: RouteRow = (Verb::Get, "/extra", Authority::NonOwner, RouteEffect::Read);
        let router = || Router::<()>::new().route("/read", get(|| async {}));
        assert_table_matches("one route", &router(), &[READ]);
        for (name, table) in [
            ("unlisted", &[] as RouteTable),
            ("duplicate", &[READ, READ]),
            ("stale", &[READ, EXTRA]),
        ] {
            assert!(
                catch_unwind(|| assert_table_matches(name, &router(), table)).is_err(),
                "{name} route passed the table check"
            );
        }

        let read = ((Verb::Get, "/read"), RouteEffect::Read);
        let extra = ((Verb::Get, "/extra"), RouteEffect::Read);
        let changed = ((Verb::Get, "/read"), RouteEffect::Static);
        assert_effects_match("one route", &[READ], &BTreeMap::from([read]));
        // An empty table isolates the empty-fixture check from the check
        // for routes missing from the fixture.
        for (name, table, fixture) in [
            ("empty", &[] as RouteTable, BTreeMap::new()),
            ("unknown", &[READ], BTreeMap::from([read, extra])),
            ("unnamed", &[READ, EXTRA], BTreeMap::from([read])),
            ("relabeled", &[READ], BTreeMap::from([changed])),
        ] {
            assert!(
                catch_unwind(|| assert_effects_match(name, table, &fixture)).is_err(),
                "{name} fixture passed the effect check"
            );
        }

        let state = crate::state::test_support::make_test_state(false);
        for (name, router, table, effects) in [
            (
                "workspace",
                crate::router(Arc::clone(&state)),
                WORKSPACE_TENANT,
                workspace_effects(),
            ),
            (
                "terminal",
                crate::terminal_router(state),
                TERMINAL_TENANT,
                terminal_effects(),
            ),
        ] {
            assert_table_matches(name, &router, table);
            assert_effects_match(name, table, &effects.0);
        }
    }

    /// The ratchet is only as good as the walk, so pin the walk against a
    /// router whose routes are known: two verbs on one path, a wildcard, an
    /// `any()` handler, a mounted service, a route layer, a nested router,
    /// and the fallback, and the absence of a fallback where none is set.
    #[test]
    fn the_walker_reads_every_verb_path_and_fallback_a_router_mounts() {
        async fn ok() {}
        let service = tower::service_fn(|_: Request<Body>| async {
            Ok::<_, Infallible>(Response::new(Body::empty()))
        });
        let nested: Router = Router::new().route("/inner", get(ok));
        let router: Router = Router::new()
            .route("/a", get(ok).post(ok))
            .route("/b/{*rest}", put(ok))
            .route("/c/{id}", any(ok))
            .route_service("/d", service)
            .route_layer(axum::middleware::from_fn(
                |req, next: axum::middleware::Next| next.run(req),
            ))
            .nest("/n", nested)
            .fallback(ok);

        let every_verb = [
            Verb::Get,
            Verb::Post,
            Verb::Put,
            Verb::Patch,
            Verb::Delete,
            Verb::Options,
            Verb::Trace,
            Verb::Connect,
        ];
        let mut expected: BTreeSet<(Verb, String)> = [
            (Verb::Get, "/a"),
            (Verb::Post, "/a"),
            (Verb::Put, "/b/{*rest}"),
            (Verb::Get, "/n/inner"),
            (Verb::Any, FALLBACK),
        ]
        .into_iter()
        .map(|(verb, path)| (verb, path.to_string()))
        .collect();
        for verb in every_verb {
            expected.insert((verb, "/c/{id}".to_string()));
            expected.insert((verb, "/d".to_string()));
        }
        assert_eq!(mounted_routes(&router), expected);

        let without_fallback: Router = Router::new().route("/only", get(ok));
        assert_eq!(
            mounted_routes(&without_fallback),
            BTreeSet::from([(Verb::Get, "/only".to_string())])
        );
        assert!(mounted_routes(&Router::<()>::new()).is_empty());
    }

    fn launcher_host() -> Arc<chan_library::WorkspaceHost> {
        let dir = tempfile::tempdir().expect("tempdir");
        let library =
            chan_workspace::Library::open_at(dir.path().join("config.toml")).expect("library");
        // The host keeps the config path; the directory must outlive the test.
        std::mem::forget(dir);
        Arc::new(chan_library::WorkspaceHost::new(
            library,
            crate::route_builder(),
        ))
    }

    const LAUNCHER_BEARER: &str = "launcher-bearer";

    fn bearer_cell(token: &str) -> crate::routes::LauncherBearer {
        Arc::new(std::sync::RwLock::new(token.to_string()))
    }

    /// Every surface the launcher bundle is installed on: bearer-gated or not,
    /// with or without a bound serve address, each with the bearer a local
    /// caller presents to it. They mount one route set.
    fn launcher_surfaces() -> Vec<(&'static str, Router, Option<crate::routes::LauncherBearer>)> {
        let bound = || {
            let cell = OnceLock::new();
            let _ = cell.set("127.0.0.1:8080".parse().expect("addr"));
            Some(Arc::new(cell))
        };
        let bearer = || Some(bearer_cell(LAUNCHER_BEARER));
        vec![
            (
                "bearer, bound",
                crate::routes::launcher_router(launcher_host(), bearer(), bound()),
                bearer(),
            ),
            (
                "bearer, unbound",
                crate::routes::launcher_router(launcher_host(), bearer(), None),
                bearer(),
            ),
            (
                "public, bound",
                crate::routes::launcher_router(launcher_host(), None, bound()),
                None,
            ),
            (
                "public, unbound",
                crate::routes::launcher_router(launcher_host(), None, None),
                None,
            ),
        ]
    }

    #[test]
    fn every_workspace_tenant_route_declares_its_authority() {
        let router = crate::router(crate::state::test_support::make_test_state(false));
        assert_table_matches("workspace tenant", &router, WORKSPACE_TENANT);
    }

    #[test]
    fn every_terminal_tenant_route_declares_its_authority() {
        let router = crate::terminal_router(crate::state::test_support::make_test_state(false));
        assert_table_matches("terminal tenant", &router, TERMINAL_TENANT);
    }

    /// A method router that names verbs counts only those past its 405
    /// fallback; one that names none, an `any()` handler, counts every verb.
    #[test]
    fn the_walker_counts_named_verbs_past_the_method_fallback() {
        async fn ok() {}
        let router: Router = Router::new()
            .route("/a", get(ok).post(ok))
            .route("/c/{id}", any(ok))
            .method_not_allowed_fallback(crate::error::method_not_allowed);
        let mut expected: BTreeSet<(Verb, String)> = [(Verb::Get, "/a"), (Verb::Post, "/a")]
            .into_iter()
            .map(|(verb, path)| (verb, path.to_string()))
            .collect();
        for verb in [
            Verb::Get,
            Verb::Post,
            Verb::Put,
            Verb::Patch,
            Verb::Delete,
            Verb::Options,
            Verb::Trace,
            Verb::Connect,
        ] {
            expected.insert((verb, "/c/{id}".to_string()));
        }
        assert_eq!(mounted_routes(&router), expected);
    }

    #[test]
    fn every_launcher_route_declares_its_authority() {
        for (surface, router, _) in launcher_surfaces() {
            assert_table_matches(&format!("launcher ({surface})"), &router, LAUNCHER);
        }
    }

    #[tokio::test]
    async fn every_caller_meets_the_declared_authority_on_every_workspace_tenant_route() {
        let state = crate::state::test_support::make_test_state_with_token("workspace-bearer");
        assert_callers_meet_table(
            "workspace tenant",
            crate::router(state),
            WORKSPACE_TENANT,
            Some(bearer_cell("workspace-bearer")),
        )
        .await;
    }

    #[tokio::test]
    async fn every_caller_meets_the_declared_authority_on_every_terminal_tenant_route() {
        let state = crate::state::test_support::make_test_state_with_token("terminal-bearer");
        assert_callers_meet_table(
            "terminal tenant",
            crate::terminal_router(state),
            TERMINAL_TENANT,
            Some(bearer_cell("terminal-bearer")),
        )
        .await;
    }

    #[tokio::test]
    async fn uncounted_verbs_are_refused_on_every_workspace_tenant_route() {
        let state = crate::state::test_support::make_test_state_with_token("workspace-bearer");
        assert_uncounted_verbs_refused(
            "workspace tenant",
            crate::router(state),
            Some(bearer_cell("workspace-bearer")),
        )
        .await;
    }

    #[tokio::test]
    async fn uncounted_verbs_are_refused_on_every_terminal_tenant_route() {
        let state = crate::state::test_support::make_test_state_with_token("terminal-bearer");
        assert_uncounted_verbs_refused(
            "terminal tenant",
            crate::terminal_router(state),
            Some(bearer_cell("terminal-bearer")),
        )
        .await;
    }

    #[tokio::test]
    async fn uncounted_verbs_are_refused_on_every_launcher_route() {
        for (surface, router, bearer) in launcher_surfaces() {
            assert_uncounted_verbs_refused(&format!("launcher ({surface})"), router, bearer).await;
        }
    }

    /// The launcher's routes whose only extractor before the handler is the
    /// WebSocket upgrade. The reverse-tunnel legs take their query first.
    const LAUNCHER_UPGRADES: &[&str] = &[
        "/api/library/windows/watch",
        "/api/library/local-color/watch",
        "/api/library/local-theme/watch",
    ];

    #[tokio::test]
    async fn framework_refusals_are_enveloped_on_every_launcher_route() {
        for (surface, router, bearer) in launcher_surfaces() {
            assert_framework_refusals_enveloped(
                &format!("launcher ({surface})"),
                router,
                LAUNCHER,
                bearer,
                LAUNCHER_UPGRADES,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn every_caller_meets_the_declared_authority_on_every_launcher_route() {
        for (surface, router, bearer) in launcher_surfaces() {
            assert_callers_meet_table(&format!("launcher ({surface})"), router, LAUNCHER, bearer)
                .await;
        }
    }

    /// A fixture under construction: each call names the rows of one effect,
    /// and a row named twice fails.
    struct Effects(std::collections::BTreeMap<(Verb, &'static str), RouteEffect>);

    impl Effects {
        fn rows(&mut self, effect: RouteEffect, verb: Verb, paths: &[&'static str]) {
            for path in paths {
                assert!(
                    self.0.insert((verb, *path), effect).is_none(),
                    "the fixture names {verb:?} {path} twice"
                );
            }
        }

        fn gated(&mut self, op: OpId, verb: Verb, path: &'static str) {
            self.rows(RouteEffect::Gated(op), verb, &[path]);
        }
    }

    /// What the workspace tenant's rows do, written by hand apart from the
    /// table: every gated row with its operation, every mixed row with each
    /// of its arms, and every other row by its class.
    fn workspace_effects() -> Effects {
        use Verb::{Any, Connect, Delete, Get, Options, Patch, Post, Put, Trace};

        let mut fixture = Effects(Default::default());
        // Writers of workspace paths.
        fixture.gated(OpId::DeletePath, Delete, "/api/fs/{*path}");
        fixture.gated(OpId::CreatePath, Post, "/api/fs");
        fixture.gated(OpId::MovePaths, Post, "/api/move");
        fixture.gated(OpId::TransferPaths, Post, "/api/fs/transfer");
        fixture.gated(
            OpId::ResolveConflict,
            Post,
            "/api/session-conflicts/resolve",
        );
        fixture.gated(OpId::ImportContacts, Post, "/api/contacts/import");
        fixture.gated(OpId::WriteTeamConfig, Post, "/api/team-config/write");
        fixture.gated(OpId::PromoteDraft, Post, "/api/drafts/promote");
        // The session rows: both sockets and the sync exchange.
        fixture.gated(OpId::DocSocket, Get, "/api/doc/ws");
        fixture.gated(OpId::DocSync, Post, "/api/doc/sync");
        fixture.gated(OpId::SceneSocket, Get, "/api/scene/ws");
        // The lifecycle rows.
        fixture.gated(OpId::StorageReset, Post, "/api/storage/reset");
        fixture.gated(OpId::MetadataImport, Post, "/api/metadata/import");
        // Sidecar writers: the draft store and the window layout blobs.
        fixture.gated(OpId::DraftCreate, Post, "/api/drafts/new");
        fixture.gated(OpId::DiagramCreate, Post, "/api/diagrams/new");
        fixture.gated(OpId::DraftDiscard, Post, "/api/drafts/discard");
        fixture.gated(OpId::SessionPut, Put, "/api/session");
        fixture.gated(OpId::SessionDelete, Delete, "/api/session");
        // Settings and derived state.
        fixture.gated(OpId::RequestRebuild, Post, "/api/index/rebuild");
        fixture.gated(OpId::SetReports, Post, "/api/index/reports/enable");
        fixture.gated(OpId::SetReports, Post, "/api/index/reports/disable");
        fixture.gated(OpId::SetScreensaver, Patch, "/api/screensaver/state");
        fixture.gated(OpId::SetScreensaverPin, Post, "/api/screensaver/pin");
        fixture.gated(OpId::ClearScreensaverPin, Delete, "/api/screensaver/pin");
        fixture.gated(OpId::SetExcludedDirs, Put, "/api/index/excluded-dirs");
        fixture.gated(OpId::PreflightDecision, Post, "/api/preflight/decision");
        #[cfg(feature = "embeddings")]
        {
            fixture.gated(OpId::SetSemantic, Post, "/api/index/semantic/enable");
            fixture.gated(OpId::SetSemantic, Post, "/api/index/semantic/disable");
            fixture.gated(
                OpId::DownloadSemanticModel,
                Post,
                "/api/index/semantic/download",
            );
            fixture.gated(OpId::SetSemanticModel, Patch, "/api/index/semantic/model");
        }
        // The mixed rows, arm by arm.
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(Branch::Workspace, ArmEffect::Gated(OpId::ReadFile)),
                Arm(Branch::Draft, ArmEffect::Pinned(OpId::ReadDraft)),
                Arm(
                    Branch::Filesystem,
                    ArmEffect::External(ExternalKind::Filesystem),
                ),
            ]),
            Get,
            &["/api/fs/{*path}"],
        );
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(Branch::Workspace, ArmEffect::Gated(OpId::WriteFile)),
                Arm(Branch::Draft, ArmEffect::Gated(OpId::DraftWrite)),
            ]),
            Put,
            &["/api/fs/{*path}"],
        );
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(Branch::Workspace, ArmEffect::Gated(OpId::UploadFile)),
                Arm(Branch::FsInside, ArmEffect::Gated(OpId::FsCreateUpload)),
                Arm(Branch::FsOtherRoot, ArmEffect::Refuse),
                Arm(
                    Branch::FsOutside,
                    ArmEffect::External(ExternalKind::Filesystem),
                ),
            ]),
            Post,
            &["/api/fs/upload"],
        );
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(Branch::Workspace, ArmEffect::Gated(OpId::AttachFile)),
                Arm(Branch::Draft, ArmEffect::Gated(OpId::DraftAttach)),
            ]),
            Post,
            &["/api/attachments"],
        );
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(Branch::Workspace, ArmEffect::Gated(OpId::OpenPath)),
                Arm(Branch::GraphLink, ArmEffect::Control),
                Arm(Branch::VncUri, ArmEffect::Control),
                Arm(Branch::HostOpen, ArmEffect::Forward),
            ]),
            Post,
            &["/api/open"],
        );
        // Reads, whatever their verb.
        fixture.rows(
            RouteEffect::Read,
            Get,
            &[
                "/api/workspace",
                "/api/workspace/bootstrap",
                "/api/cloud-workspaces",
                "/api/fs",
                "/api/drafts",
                "/api/search/files",
                "/api/search/content",
                "/api/index/status",
                "/api/indexing/state",
                "/api/index/excluded-dirs",
                "/api/preflight",
                "/api/link-targets",
                "/api/resolve-link",
                "/api/headings/{*path}",
                "/api/links",
                "/api/graph",
                "/api/graph/languages",
                "/api/fs-graph",
                "/api/inspector",
                "/api/mentions",
                "/api/backlinks/{*path}",
                "/api/report/file",
                "/api/report/prefix",
                "/api/report/dir",
                "/api/config",
                "/api/build-info",
                "/api/metrics",
                "/api/extensions",
                "/api/session",
                "/api/sessions",
                "/api/windows",
                "/api/contacts",
                "/api/health",
                "/api/index/reports/state",
                "/api/screensaver/state",
            ],
        );
        #[cfg(feature = "embeddings")]
        fixture.rows(
            RouteEffect::Read,
            Get,
            &["/api/index/semantic/state", "/api/index/semantic/models"],
        );
        fixture.rows(
            RouteEffect::Read,
            Post,
            &[
                "/api/search/workspace",
                "/api/drafts/inspect",
                "/api/drafts/terminal-paths",
                "/api/team-config/read",
                "/api/metadata/export",
                "/api/screensaver/verify",
            ],
        );
        // Configuration, the buses and client sessions.
        fixture.rows(RouteEffect::Control, Patch, &["/api/config"]);
        fixture.rows(
            RouteEffect::Control,
            Post,
            &[
                "/api/transfers/cancel",
                "/api/survey/reply",
                "/api/window/reply",
                "/api/session/handover/reply",
                "/api/session/resume",
            ],
        );
        fixture.rows(RouteEffect::Control, Get, &["/ws"]);
        // The terminal sessions.
        let pty = RouteEffect::External(ExternalKind::Pty);
        fixture.rows(
            pty,
            Get,
            &[
                "/api/terminal/ws",
                "/api/terminal/next-name",
                "/api/terminal/shells",
                "/api/terminals/roster",
            ],
        );
        fixture.rows(
            pty,
            Post,
            &[
                "/api/terminals",
                "/api/terminals/{session}/restart",
                "/api/terminals/{session}/broadcast",
                "/api/terminals/{session}/tmux-request",
            ],
        );
        fixture.rows(pty, Delete, &["/api/terminals/{session}"]);
        fixture.rows(
            RouteEffect::External(ExternalKind::Vnc),
            Get,
            &["/api/vnc/ws"],
        );
        // The extension proxy answers every verb on both of its paths.
        for verb in [Get, Post, Put, Patch, Delete, Options, Trace, Connect] {
            fixture.rows(
                RouteEffect::External(ExternalKind::Extension),
                verb,
                &[
                    "/_chan/extensions/{id}/{capability}/",
                    "/_chan/extensions/{id}/{capability}/{*path}",
                ],
            );
        }
        fixture.rows(RouteEffect::Static, Any, &[FALLBACK]);
        fixture
    }

    /// What the terminal tenant's rows do, written by hand apart from the
    /// table. None of them holds a ticket: its two mixed rows have external
    /// arms only, and its session writes are layout blobs outside any
    /// workspace.
    fn terminal_effects() -> Effects {
        use Verb::{Any, Delete, Get, Patch, Post, Put};

        let mut fixture = Effects(Default::default());
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(
                    Branch::Standalone,
                    ArmEffect::External(ExternalKind::Standalone),
                ),
                Arm(Branch::NoFiles, ArmEffect::Refuse),
                Arm(
                    Branch::Filesystem,
                    ArmEffect::External(ExternalKind::Filesystem),
                ),
            ]),
            Get,
            &["/api/fs/{*path}"],
        );
        fixture.rows(
            RouteEffect::Mixed(&[
                Arm(
                    Branch::Standalone,
                    ArmEffect::External(ExternalKind::Standalone),
                ),
                Arm(
                    Branch::Filesystem,
                    ArmEffect::External(ExternalKind::Filesystem),
                ),
            ]),
            Post,
            &["/api/fs/upload"],
        );
        let standalone = RouteEffect::External(ExternalKind::Standalone);
        fixture.rows(standalone, Get, &["/api/fs/context", "/api/fs"]);
        fixture.rows(
            standalone,
            Post,
            &[
                "/api/fs",
                "/api/move",
                "/api/fs/transfer",
                "/api/attachments",
                "/api/drafts/new",
                "/api/diagrams/new",
                "/api/drafts/inspect",
                "/api/drafts/discard",
                "/api/drafts/promote",
            ],
        );
        fixture.rows(standalone, Put, &["/api/fs/{*path}"]);
        fixture.rows(standalone, Delete, &["/api/fs/{*path}"]);
        let pty = RouteEffect::External(ExternalKind::Pty);
        fixture.rows(
            pty,
            Get,
            &[
                "/api/terminal/ws",
                "/api/terminal/next-name",
                "/api/terminal/shells",
                "/api/terminals/roster",
            ],
        );
        fixture.rows(
            pty,
            Post,
            &[
                "/api/terminals",
                "/api/terminals/{session}/restart",
                "/api/terminals/{session}/broadcast",
                "/api/terminals/{session}/tmux-request",
            ],
        );
        fixture.rows(pty, Delete, &["/api/terminals/{session}"]);
        fixture.rows(
            RouteEffect::External(ExternalKind::Vnc),
            Get,
            &["/api/vnc/ws"],
        );
        fixture.rows(
            RouteEffect::Read,
            Get,
            &[
                "/api/build-info",
                "/api/metrics",
                "/api/health",
                "/api/config",
                "/api/session",
                "/api/sessions",
                "/api/windows",
            ],
        );
        fixture.rows(RouteEffect::Control, Patch, &["/api/config"]);
        fixture.rows(RouteEffect::Control, Put, &["/api/session"]);
        fixture.rows(RouteEffect::Control, Delete, &["/api/session"]);
        fixture.rows(
            RouteEffect::Control,
            Post,
            &[
                "/api/transfers/cancel",
                "/api/session/resume",
                "/api/window/reply",
                "/api/survey/reply",
                "/api/session/handover/reply",
            ],
        );
        fixture.rows(RouteEffect::Control, Get, &["/ws"]);
        fixture.rows(RouteEffect::Static, Any, &[FALLBACK]);
        fixture
    }

    /// How many rows of `table` state an effect `class` takes.
    fn count(table: RouteTable, class: impl Fn(RouteEffect) -> bool) -> usize {
        table.iter().filter(|row| class(row.3)).count()
    }

    #[test]
    fn every_workspace_tenant_row_states_the_effect_of_its_fixture() {
        let fixture = workspace_effects();
        assert_effects_match("workspace tenant", WORKSPACE_TENANT, &fixture.0);
        let embeddings = if cfg!(feature = "embeddings") { 4 } else { 0 };
        assert_eq!(
            count(WORKSPACE_TENANT, |e| matches!(e, RouteEffect::Gated(_))),
            26 + embeddings
        );
        assert_eq!(
            count(WORKSPACE_TENANT, |e| matches!(e, RouteEffect::Mixed(_))),
            5
        );
        assert_eq!(
            WORKSPACE_TENANT.len(),
            if cfg!(feature = "embeddings") {
                112
            } else {
                106
            }
        );
    }

    #[test]
    fn every_terminal_tenant_row_states_the_effect_of_its_fixture() {
        let fixture = terminal_effects();
        assert_effects_match("terminal tenant", TERMINAL_TENANT, &fixture.0);
        assert_eq!(
            count(TERMINAL_TENANT, |e| matches!(e, RouteEffect::Gated(_))),
            0,
            "a terminal tenant holds no ticket"
        );
        assert_eq!(TERMINAL_TENANT.len(), 42);
    }

    /// Each operation is of the class this list gives it, a list written
    /// apart from the operations' own: thirteen writers of workspace paths,
    /// two reads behind a ticket, three session operations, two swaps of the
    /// cell, seven writers of the draft store and the layout blobs, and the
    /// writers of settings and derived state. It names every operation the
    /// workspace table's rows and arms run, and no other.
    #[test]
    fn every_operation_is_of_its_class() {
        use OpClass::{Admin, Direct, Lifecycle, Session, Sidecar, TicketRead};

        let always = [
            (OpId::WriteFile, Direct),
            (OpId::DeletePath, Direct),
            (OpId::CreatePath, Direct),
            (OpId::UploadFile, Direct),
            (OpId::FsCreateUpload, Direct),
            (OpId::MovePaths, Direct),
            (OpId::TransferPaths, Direct),
            (OpId::ResolveConflict, Direct),
            (OpId::PromoteDraft, Direct),
            (OpId::AttachFile, Direct),
            (OpId::ImportContacts, Direct),
            (OpId::WriteTeamConfig, Direct),
            (OpId::OpenPath, Direct),
            (OpId::ReadFile, TicketRead),
            (OpId::ReadDraft, TicketRead),
            (OpId::DocSocket, Session),
            (OpId::SceneSocket, Session),
            (OpId::DocSync, Session),
            (OpId::StorageReset, Lifecycle),
            (OpId::MetadataImport, Lifecycle),
            (OpId::DraftCreate, Sidecar),
            (OpId::DiagramCreate, Sidecar),
            (OpId::DraftDiscard, Sidecar),
            (OpId::DraftWrite, Sidecar),
            (OpId::DraftAttach, Sidecar),
            (OpId::SessionPut, Sidecar),
            (OpId::SessionDelete, Sidecar),
            (OpId::RequestRebuild, Admin),
            (OpId::SetReports, Admin),
            (OpId::SetScreensaver, Admin),
            (OpId::SetScreensaverPin, Admin),
            (OpId::ClearScreensaverPin, Admin),
            (OpId::SetExcludedDirs, Admin),
            (OpId::PreflightDecision, Admin),
        ];
        #[cfg(feature = "embeddings")]
        let semantic = [
            (OpId::SetSemantic, Admin),
            (OpId::SetSemanticModel, Admin),
            (OpId::DownloadSemanticModel, Admin),
        ];
        #[cfg(not(feature = "embeddings"))]
        let semantic: [(OpId, OpClass); 0] = [];
        let listed: Vec<(OpId, OpClass)> = always.into_iter().chain(semantic).collect();
        for (op, class) in &listed {
            assert_eq!(op.class(), *class, "{op:?}");
        }
        for (class, count) in [
            (Direct, 13),
            (TicketRead, 2),
            (Session, 3),
            (Lifecycle, 2),
            (Sidecar, 7),
            (Admin, if cfg!(feature = "embeddings") { 10 } else { 7 }),
        ] {
            assert_eq!(
                listed.iter().filter(|(_, of)| *of == class).count(),
                count,
                "{class:?}"
            );
        }

        let mut run: Vec<OpId> = Vec::new();
        for &(.., effect) in WORKSPACE_TENANT {
            let ops: Vec<OpId> = match effect {
                RouteEffect::Gated(op) => vec![op],
                RouteEffect::Mixed(arms) => arms
                    .iter()
                    .filter_map(|Arm(_, arm)| match arm {
                        ArmEffect::Gated(op) | ArmEffect::Pinned(op) => Some(*op),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            for op in ops {
                if !run.contains(&op) {
                    run.push(op);
                }
            }
        }
        for op in &run {
            assert!(
                listed.iter().any(|(named, _)| named == op),
                "{op:?} has no class in the list"
            );
        }
        assert_eq!(
            run.len(),
            listed.len(),
            "the list names an operation no row runs, or one twice"
        );
    }

    /// The launcher's and the devserver's rows are their own management,
    /// the process's readings and the shell: none touches a workspace.
    #[test]
    fn host_tables_state_no_workspace_effect() {
        assert_eq!(LAUNCHER.len(), 56);
        assert_eq!(PHONE_LAUNCHER.len(), 54);
        assert_eq!(DEVSERVER.len(), 10);
        for (name, table, host_admin, read, fallback) in [
            ("launcher", LAUNCHER, 54, 1, RouteEffect::Static),
            ("phone launcher", PHONE_LAUNCHER, 52, 1, RouteEffect::Static),
            ("devserver", DEVSERVER, 8, 2, RouteEffect::HostAdmin),
        ] {
            assert_eq!(
                count(table, |e| e == RouteEffect::HostAdmin),
                host_admin,
                "{name}: host administration rows"
            );
            assert_eq!(
                count(table, |e| e == RouteEffect::Read),
                read,
                "{name}: reading rows"
            );
            let other = count(table, |e| {
                !matches!(
                    e,
                    RouteEffect::HostAdmin | RouteEffect::Read | RouteEffect::Static
                )
            });
            assert_eq!(other, 0, "{name}: rows of another effect");
            assert_eq!(
                super::row(table, Verb::Any, FALLBACK).map(|row| row.3),
                Some(fallback),
                "{name}: the fallback's effect"
            );
        }
    }

    const PHONE_BEARER: &str = "phone-bearer";

    /// The phone's launcher as the phone installs it, bearer-gated or not.
    fn phone_surfaces() -> Vec<(&'static str, Router, Option<crate::routes::LauncherBearer>)> {
        let build = |bearer: Option<crate::routes::LauncherBearer>| {
            let serve_addr = Arc::new(OnceLock::new());
            let local: std::net::SocketAddr = "127.0.0.1:8080".parse().expect("addr");
            let _ = serve_addr.set(local);
            crate::routes::installed_phone_launcher_router(
                &launcher_host(),
                bearer,
                serve_addr,
                Arc::new([7u8; 32]),
                Arc::new(std::sync::RwLock::new(Some(local))),
            )
        };
        vec![
            (
                "bearer",
                build(Some(bearer_cell(PHONE_BEARER))),
                Some(bearer_cell(PHONE_BEARER)),
            ),
            ("public", build(None), None),
        ]
    }

    /// The phone launcher's 54 keys, written by hand apart from its table:
    /// the launcher's routes without the reverse-tunnel legs, the listener
    /// proof, and the phone's own fallback.
    fn phone_launcher_keys() -> BTreeSet<(Verb, String)> {
        use Verb::{Any, Delete, Get, Post, Put};

        let routes: &[(&str, &[Verb])] = &[
            ("/api/metrics", &[Get]),
            ("/api/library/windows", &[Get, Post]),
            ("/api/library/windows/watch", &[Get]),
            ("/api/library/windows/{window_id}", &[Delete]),
            ("/api/library/windows/{window_id}/open", &[Post]),
            ("/api/library/windows/{window_id}/hide", &[Post]),
            ("/api/library/windows/{window_id}/live-terminals", &[Get]),
            ("/api/library/windows/{window_id}/close", &[Post]),
            ("/api/library/windows/{window_id}/native-terminal", &[Post]),
            ("/api/library/windows/{window_id}/terminal-exit", &[Post]),
            ("/api/library/windows/{window_id}/label", &[Put]),
            ("/api/library/windows/{window_id}/visibility", &[Post]),
            ("/api/library/tmux", &[Get]),
            ("/api/library/tmux/{connection}/request", &[Post]),
            ("/api/library/devservers/{id}/connect", &[Post]),
            ("/api/library/devservers/{id}/disconnect", &[Post]),
            ("/api/library/devservers/{id}/native-trust", &[Put, Delete]),
            ("/api/library/devservers/{id}/terminal", &[Post]),
            ("/api/library/devservers/{id}/workspaces/open", &[Post]),
            ("/api/library/devservers/{id}/workspaces/on", &[Post]),
            ("/api/library/devservers/{id}/workspaces/off", &[Post]),
            ("/api/library/devservers/{id}/workspaces/forget", &[Post]),
            ("/api/library/gateways/{id}/connect", &[Post]),
            ("/api/library/gateways/{id}/disconnect", &[Post]),
            ("/api/library/gateways/{id}/wireguard-key", &[Post]),
            ("/api/library/fs/pick-folder", &[Post]),
            ("/api/library/workspaces", &[Get, Post]),
            ("/api/library/workspaces/{id}/on", &[Post]),
            ("/api/library/workspaces/{id}/off", &[Post]),
            ("/api/library/workspaces/{id}", &[Delete]),
            ("/api/library/local-color", &[Get, Put]),
            ("/api/library/local-color/watch", &[Get]),
            ("/api/library/local-theme", &[Get, Put]),
            ("/api/library/local-theme/watch", &[Get]),
            ("/api/library/command-capabilities", &[Post]),
            ("/api/library/command-capabilities/{capability}", &[Get]),
            (
                "/api/library/command-capabilities/{capability}/actions",
                &[Post],
            ),
            (
                "/api/library/command-capabilities/{capability}/windows/{window_id}/launch",
                &[Get],
            ),
            (
                "/api/library/command-capabilities/{capability}/windows/{window_id}/live-terminals",
                &[Get],
            ),
            ("/api/library/gateways", &[Get, Post]),
            ("/api/library/gateways/{id}", &[Put, Delete]),
            ("/api/library/devservers", &[Get, Post]),
            ("/api/library/devservers/{id}", &[Put, Delete]),
            // The proof a probe of the phone's loopback listener asks for.
            ("/_chan/mobile/listener-proof", &[Post]),
            // `serve_phone_launcher`.
            (FALLBACK, &[Any]),
        ];
        let mut keys = BTreeSet::new();
        for (path, verbs) in routes {
            for verb in *verbs {
                assert!(
                    keys.insert((*verb, path.to_string())),
                    "the fixture names {verb:?} {path} twice"
                );
            }
        }
        keys
    }

    #[test]
    fn every_phone_launcher_route_declares_its_authority() {
        for (surface, router, _) in phone_surfaces() {
            assert_table_matches(
                &format!("phone launcher ({surface})"),
                &router,
                PHONE_LAUNCHER,
            );
        }
    }

    #[test]
    fn the_phone_launcher_table_holds_the_keys_of_its_fixture() {
        let fixture = phone_launcher_keys();
        assert_eq!(fixture.len(), 54);
        let table: BTreeSet<(Verb, String)> = PHONE_LAUNCHER
            .iter()
            .map(|(verb, path, ..)| (*verb, path.to_string()))
            .collect();
        assert_eq!(table.len(), PHONE_LAUNCHER.len(), "a key named twice");
        assert_eq!(table, fixture);
        assert!(fixture.contains(&(Verb::Post, "/_chan/mobile/listener-proof".to_string())));
        assert!(fixture.contains(&(Verb::Any, FALLBACK.to_string())));
        // It is the launcher's table without the three reverse-tunnel legs
        // and with the proof.
        let launcher: BTreeSet<(Verb, String)> = LAUNCHER
            .iter()
            .map(|(verb, path, ..)| (*verb, path.to_string()))
            .collect();
        let only_launcher: Vec<_> = launcher.difference(&table).collect();
        let only_phone: Vec<_> = table.difference(&launcher).collect();
        assert_eq!(only_launcher.len(), 3, "{only_launcher:?}");
        assert!(
            only_launcher
                .iter()
                .all(|(_, path)| path.starts_with("/api/library/tunnel/")),
            "{only_launcher:?}"
        );
        assert_eq!(
            only_phone,
            [&(Verb::Post, "/_chan/mobile/listener-proof".to_string())]
        );
    }

    #[tokio::test]
    async fn every_caller_meets_the_declared_authority_on_every_phone_launcher_route() {
        for (surface, router, bearer) in phone_surfaces() {
            assert_callers_meet_table(
                &format!("phone launcher ({surface})"),
                router,
                PHONE_LAUNCHER,
                bearer,
            )
            .await;
        }
    }

    async fn answer(router: &Router, method: &str, uri: &str) -> (axum::http::StatusCode, String) {
        use tower::ServiceExt;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    const UNCLASSIFIED: &str = r#"{"error":"unclassified route"}"#;

    /// A method router registered for a row its table holds is served as it
    /// is; one registered for no row answers the unclassified refusal to the
    /// method it was registered for, and to no other.
    #[tokio::test]
    async fn a_registration_with_no_row_serves_the_unclassified_answer() {
        use axum::http::StatusCode;

        async fn ok() {}
        let router: Router = Router::new()
            .route(
                "/api/metrics",
                super::checked(LAUNCHER, Verb::Get, "/api/metrics", get(ok)),
            )
            .route(
                "/api/unlisted",
                super::checked(LAUNCHER, Verb::Get, "/api/unlisted", get(ok)),
            )
            .route(
                "/api/library/workspaces",
                super::checked(LAUNCHER, Verb::Patch, "/api/library/workspaces", patch(ok)),
            );
        for (method, uri, expected) in [
            ("GET", "/api/metrics", StatusCode::OK),
            ("GET", "/api/unlisted", StatusCode::INTERNAL_SERVER_ERROR),
            // The refusal is the registered method's alone.
            ("POST", "/api/unlisted", StatusCode::METHOD_NOT_ALLOWED),
            // The path has rows, but none for the verb the registration named.
            (
                "PATCH",
                "/api/library/workspaces",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "GET",
                "/api/library/workspaces",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
        ] {
            let (status, body) = answer(&router, method, uri).await;
            assert_eq!(status, expected, "{method} {uri}");
            if expected == StatusCode::INTERNAL_SERVER_ERROR {
                assert_eq!(body, UNCLASSIFIED, "{method} {uri}");
            }
        }
        // The walker reads a registration with no row as the one verb it
        // named, so the table match names it.
        let mounted = mounted_routes(&router);
        assert!(mounted.contains(&(Verb::Get, "/api/unlisted".to_string())));
        assert!(!mounted.contains(&(Verb::Post, "/api/unlisted".to_string())));
    }

    /// Two methods of one path, registered apart as the launcher registers
    /// its window list and its window mint, and neither with a row: the two
    /// refusals merge into the path's one method router, and each answers
    /// its own method.
    #[tokio::test]
    async fn two_registrations_of_one_path_with_no_row_each_refuse_their_own_method() {
        use axum::http::StatusCode;

        async fn ok() {}
        const PATH: &str = "/api/unlisted";
        let list: Router =
            Router::new().route(PATH, super::checked(LAUNCHER, Verb::Get, PATH, get(ok)));
        let mint: Router =
            Router::new().route(PATH, super::checked(LAUNCHER, Verb::Post, PATH, post(ok)));
        let router = list.merge(mint);
        for method in ["GET", "POST"] {
            assert_eq!(
                answer(&router, method, PATH).await,
                (StatusCode::INTERNAL_SERVER_ERROR, UNCLASSIFIED.to_string()),
                "{method}"
            );
        }
        assert_eq!(
            answer(&router, "PUT", PATH).await.0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            mounted_routes(&router),
            BTreeSet::from([
                (Verb::Get, PATH.to_string()),
                (Verb::Post, PATH.to_string())
            ])
        );
    }

    /// A fallback is served as it is where its table's fallback row states
    /// the effect its router says it has, and answers the unclassified
    /// refusal where the row is missing or states another.
    #[tokio::test]
    async fn a_fallback_is_served_only_where_its_row_states_its_effect() {
        use axum::http::StatusCode;

        use super::test_support::{with_fallback_effect, without_fallback};

        async fn ok() {}
        let over = |table: RouteTable, effect: RouteEffect| {
            super::checked_fallback(table, effect, Router::new().fallback(ok))
        };
        for (name, table, effect) in [
            ("launcher", LAUNCHER, RouteEffect::Static),
            ("phone launcher", PHONE_LAUNCHER, RouteEffect::Static),
            ("devserver", DEVSERVER, RouteEffect::HostAdmin),
        ] {
            let other = if effect == RouteEffect::Static {
                RouteEffect::HostAdmin
            } else {
                RouteEffect::Static
            };
            assert_eq!(
                answer(&over(table, effect), "GET", "/anything").await.0,
                StatusCode::OK,
                "{name}: its own table"
            );
            for (case, refused) in [
                ("no fallback row", over(without_fallback(table), effect)),
                (
                    "a fallback row of another effect",
                    over(with_fallback_effect(table, other), effect),
                ),
                ("another effect asked of its own table", over(table, other)),
            ] {
                assert_eq!(
                    answer(&refused, "POST", "/anything").await,
                    (StatusCode::INTERNAL_SERVER_ERROR, UNCLASSIFIED.to_string()),
                    "{name}: {case}"
                );
                assert!(
                    mounted_routes(&refused).contains(&(Verb::Any, FALLBACK.to_string())),
                    "{name}: {case}: the refusal is still the router's fallback"
                );
            }
        }
    }
}

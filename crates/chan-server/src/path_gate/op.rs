//! Typed operations: who may run one, and the admit that lets it run.
//!
//! Each operation on a tenant's workspace has a marker type here, tied to
//! its [`OpId`] and to the request input it runs on. An [`Admit`] is the
//! right to run exactly one operation once: its type names the operation,
//! and it carries where it was minted, the gate and generation it was minted
//! in, and the input bound to it. An HTTP request's admit is made from the
//! ticket its row was holding and from nothing else ([`Admit::from_row`]),
//! a hosted MCP call's from the one snapshot of the tenant's cell its
//! adapter took for it ([`Admit::from_call`]), a control command's from the
//! dispatch that reached the command's body ([`Admit::from_dispatch`]), and
//! an operation's first act is [`Admit::verify`], or [`Admit::verify_on`]
//! where it also takes its tenant's state.

use std::marker::PhantomData;
use std::sync::{Arc, Weak};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::http::files::{
    ConflictResolutionBody, DeleteFileQuery, DraftWriteInput, FsCreateUploadInput, GetFsPathInput,
    ReadFileInput, UploadFileInput, WriteFileInput,
};
use super::http::{Nonce, RowKey, Spent};
#[cfg(test)]
use super::witness::Step;
use super::{PathGate, TenantWorkspace, WorkspaceCell};
use crate::extract::Multipart;
use crate::route_authority::{self, Arm, ArmEffect, Branch, OpId, RouteEffect, TenantTable};
use crate::routes::files::{CreateBody, MoveBody, MutationWindowQuery, TransferBody};
use crate::routes::preflight::DecisionBody;
use crate::routes::screensaver::PatchPayload;
use crate::routes::team_config::TeamWrite;
use crate::state::{AppState, StateAccessError};

mod sealed {
    /// Seals [`TypedOp`](super::TypedOp).
    pub trait Sealed {}

    /// Seals [`HttpOp`](super::HttpOp): a marker is an operation of a row
    /// only where this module says so.
    pub trait Http {}

    /// Seals [`McpOp`](super::McpOp): a marker is an operation of a hosted
    /// MCP tool only where this module says so.
    pub trait Mcp {}

    /// Seals [`ControlOp`](super::ControlOp): a marker is an operation of a
    /// command of the control socket only where this module says so.
    pub trait Control {}
}

/// A typed operation's marker: its identity in the route tables and the
/// request input its admit binds. Implemented only here, for the markers
/// below, and never constructed: a marker is a name, not a value.
pub(crate) trait TypedOp: sealed::Sealed + Sized + 'static {
    /// The operation, as the rows that run it name it.
    const ID: OpId;
    /// What of the request the operation runs on; the unit type for one
    /// that takes nothing.
    type Input;
}

/// An operation a route's row names: an HTTP request may be admitted to it.
/// Only this module says which operations those are: the trait's sealing
/// supertrait is private to it, so no other module implements the trait,
/// for a marker declared here or for any other type.
pub(crate) trait HttpOp: TypedOp + sealed::Http {}

/// An operation a hosted MCP tool runs: a call of the tenant's hosted text
/// adapter may be admitted to it. Only this module says which operations
/// those are, as it does for [`HttpOp`].
pub(crate) trait McpOp: TypedOp + sealed::Mcp {}

/// An operation a command of the control socket runs: the socket's dispatch
/// may mint an admit of it for a command that reaches its body. Only this
/// module says which operations those are, as it does for [`HttpOp`].
pub(crate) trait ControlOp: TypedOp + sealed::Control {}

/// Queue a full rebuild of the workspace's index.
pub(crate) struct RequestRebuild(());

impl sealed::Sealed for RequestRebuild {}

impl TypedOp for RequestRebuild {
    const ID: OpId = OpId::RequestRebuild;
    type Input = ();
}

impl sealed::Http for RequestRebuild {}

impl HttpOp for RequestRebuild {}

/// Delete a path of the workspace to its trash, on the request's query and
/// the path it names.
pub(crate) struct DeletePath(());

impl sealed::Sealed for DeletePath {}

impl TypedOp for DeletePath {
    const ID: OpId = OpId::DeletePath;
    type Input = (DeleteFileQuery, String);
}

impl sealed::Http for DeletePath {}

impl HttpOp for DeletePath {}

/// Create a file or a folder in the workspace, on the request's query and
/// its body.
pub(crate) struct CreatePath(());

impl sealed::Sealed for CreatePath {}

impl TypedOp for CreatePath {
    const ID: OpId = OpId::CreatePath;
    type Input = (MutationWindowQuery, CreateBody);
}

impl sealed::Http for CreatePath {}

impl HttpOp for CreatePath {}

/// Move one path of the workspace and rewrite the links to it, on the
/// request's query and its body.
pub(crate) struct MovePaths(());

impl sealed::Sealed for MovePaths {}

impl TypedOp for MovePaths {
    const ID: OpId = OpId::MovePaths;
    type Input = (MutationWindowQuery, MoveBody);
}

impl sealed::Http for MovePaths {}

impl HttpOp for MovePaths {}

/// Move or copy a batch of paths of the workspace into one folder, on the
/// request's query, its headers and its body.
pub(crate) struct TransferPaths(());

impl sealed::Sealed for TransferPaths {}

impl TypedOp for TransferPaths {
    const ID: OpId = OpId::TransferPaths;
    type Input = (MutationWindowQuery, HeaderMap, TransferBody);
}

impl sealed::Http for TransferPaths {}

impl HttpOp for TransferPaths {}

/// Resolve the conflict of a live session with its file, on the request's
/// body.
pub(crate) struct ResolveConflict(());

impl sealed::Sealed for ResolveConflict {}

impl TypedOp for ResolveConflict {
    const ID: OpId = OpId::ResolveConflict;
    type Input = ConflictResolutionBody;
}

impl sealed::Http for ResolveConflict {}

impl HttpOp for ResolveConflict {}

/// Import a contact CSV as one note per contact, on the request's query and
/// its multipart body, which the operation reads.
pub(crate) struct ImportContacts(());

impl sealed::Sealed for ImportContacts {}

impl TypedOp for ImportContacts {
    const ID: OpId = OpId::ImportContacts;
    type Input = (MutationWindowQuery, Multipart);
}

impl sealed::Http for ImportContacts {}

impl HttpOp for ImportContacts {}

/// Write a team's directory, its `config.toml` and its `bootstrap.md`, on
/// the write its caller checked and the window that requested it.
pub(crate) struct WriteTeamConfig(());

impl sealed::Sealed for WriteTeamConfig {}

impl TypedOp for WriteTeamConfig {
    const ID: OpId = OpId::WriteTeamConfig;
    type Input = (TeamWrite, Option<String>);
}

impl sealed::Http for WriteTeamConfig {}

impl HttpOp for WriteTeamConfig {}

impl sealed::Control for WriteTeamConfig {}

impl ControlOp for WriteTeamConfig {}

/// Turn the workspace's code report on or off. Two rows run it and neither
/// binds a value: the row an admit was minted for says which.
pub(crate) struct SetReports(());

impl sealed::Sealed for SetReports {}

impl TypedOp for SetReports {
    const ID: OpId = OpId::SetReports;
    type Input = ();
}

impl sealed::Http for SetReports {}

impl HttpOp for SetReports {}

/// Change the screensaver's settings, on the request's body: the fields it
/// names, its timeout already found within the bounds.
pub(crate) struct SetScreensaver(());

impl sealed::Sealed for SetScreensaver {}

impl TypedOp for SetScreensaver {
    const ID: OpId = OpId::SetScreensaver;
    type Input = PatchPayload;
}

impl sealed::Http for SetScreensaver {}

impl HttpOp for SetScreensaver {}

/// Store the screensaver's PIN hash, on the bytes the request's body
/// decoded to, which are not empty.
pub(crate) struct SetScreensaverPin(());

impl sealed::Sealed for SetScreensaverPin {}

impl TypedOp for SetScreensaverPin {
    const ID: OpId = OpId::SetScreensaverPin;
    type Input = Vec<u8>;
}

impl sealed::Http for SetScreensaverPin {}

impl HttpOp for SetScreensaverPin {}

/// Clear the screensaver's PIN hash.
pub(crate) struct ClearScreensaverPin(());

impl sealed::Sealed for ClearScreensaverPin {}

impl TypedOp for ClearScreensaverPin {
    const ID: OpId = OpId::ClearScreensaverPin;
    type Input = ();
}

impl sealed::Http for ClearScreensaverPin {}

impl HttpOp for ClearScreensaverPin {}

/// Replace the directory names the workspace's own walk skips, on the names
/// as the request sent them and as they are stored: trimmed, lower-cased,
/// with no blank, no path and no name twice.
pub(crate) struct SetExcludedDirs(());

impl sealed::Sealed for SetExcludedDirs {}

impl TypedOp for SetExcludedDirs {
    const ID: OpId = OpId::SetExcludedDirs;
    type Input = (Vec<String>, Vec<String>);
}

impl sealed::Http for SetExcludedDirs {}

impl HttpOp for SetExcludedDirs {}

/// Apply a choice the boot overlay offered, on the request's body: the step
/// and the choice, neither judged yet.
pub(crate) struct PreflightDecision(());

impl sealed::Sealed for PreflightDecision {}

impl TypedOp for PreflightDecision {
    const ID: OpId = OpId::PreflightDecision;
    type Input = DecisionBody;
}

impl sealed::Http for PreflightDecision {}

impl HttpOp for PreflightDecision {}

/// Turn the workspace's semantic search on or off. Two rows run it and
/// neither binds a value: the row an admit was minted for says which.
#[cfg(feature = "embeddings")]
pub(crate) struct SetSemantic(());

#[cfg(feature = "embeddings")]
impl sealed::Sealed for SetSemantic {}

#[cfg(feature = "embeddings")]
impl TypedOp for SetSemantic {
    const ID: OpId = OpId::SetSemantic;
    type Input = ();
}

#[cfg(feature = "embeddings")]
impl sealed::Http for SetSemantic {}

#[cfg(feature = "embeddings")]
impl HttpOp for SetSemantic {}

/// Set the workspace's embedding model, on the id the request named:
/// trimmed, and one of the models on offer.
#[cfg(feature = "embeddings")]
pub(crate) struct SetSemanticModel(());

#[cfg(feature = "embeddings")]
impl sealed::Sealed for SetSemanticModel {}

#[cfg(feature = "embeddings")]
impl TypedOp for SetSemanticModel {
    const ID: OpId = OpId::SetSemanticModel;
    type Input = String;
}

#[cfg(feature = "embeddings")]
impl sealed::Http for SetSemanticModel {}

#[cfg(feature = "embeddings")]
impl HttpOp for SetSemanticModel {}

/// Admit a fetch of the workspace's embedding model into the machine's
/// model cache. The fetch itself is the route's and writes nothing of the
/// workspace.
#[cfg(feature = "embeddings")]
pub(crate) struct DownloadSemanticModel(());

#[cfg(feature = "embeddings")]
impl sealed::Sealed for DownloadSemanticModel {}

#[cfg(feature = "embeddings")]
impl TypedOp for DownloadSemanticModel {
    const ID: OpId = OpId::DownloadSemanticModel;
    type Input = ();
}

#[cfg(feature = "embeddings")]
impl sealed::Http for DownloadSemanticModel {}

#[cfg(feature = "embeddings")]
impl HttpOp for DownloadSemanticModel {}

/// Read a file of the workspace: for an HTTP request on the path it names,
/// its query and its headers, and for a hosted MCP call on what the call's
/// opening read for it and the offset it asks.
pub(crate) struct ReadFile(());

impl sealed::Sealed for ReadFile {}

impl TypedOp for ReadFile {
    const ID: OpId = OpId::ReadFile;
    type Input = ReadFileInput;
}

impl sealed::Http for ReadFile {}

impl HttpOp for ReadFile {}

impl sealed::Mcp for ReadFile {}

impl McpOp for ReadFile {}

/// Read a file of a draft under a pin of the draft, on the path the request
/// names, its query and its headers.
pub(crate) struct ReadDraft(());

impl sealed::Sealed for ReadDraft {}

impl TypedOp for ReadDraft {
    const ID: OpId = OpId::ReadDraft;
    type Input = GetFsPathInput;
}

impl sealed::Http for ReadDraft {}

impl HttpOp for ReadDraft {}

/// Write the whole text of a file of the workspace: for an HTTP request on
/// the path it names, the conditions its query states and its body, and for
/// a hosted MCP call on what the call's opening read for it, the text and
/// the claims it names.
pub(crate) struct WriteFile(());

impl sealed::Sealed for WriteFile {}

impl TypedOp for WriteFile {
    const ID: OpId = OpId::WriteFile;
    type Input = WriteFileInput;
}

impl sealed::Http for WriteFile {}

impl HttpOp for WriteFile {}

impl sealed::Mcp for WriteFile {}

impl McpOp for WriteFile {}

/// Write the whole text of a file of a draft under a pin of the draft, on
/// the path the request names, the draft's lifetime id, the asking window,
/// the conditions the query states and the request's body.
pub(crate) struct DraftWrite(());

impl sealed::Sealed for DraftWrite {}

impl TypedOp for DraftWrite {
    const ID: OpId = OpId::DraftWrite;
    type Input = DraftWriteInput;
}

impl sealed::Http for DraftWrite {}

impl HttpOp for DraftWrite {}

/// Upload a file into the workspace, creating it in a folder or replacing a
/// file, on the request's headers and its multipart body, the export job
/// the upload belongs to and the window the request names.
pub(crate) struct UploadFile(());

impl sealed::Sealed for UploadFile {}

impl TypedOp for UploadFile {
    const ID: OpId = OpId::UploadFile;
    type Input = UploadFileInput;
}

impl sealed::Http for UploadFile {}

impl HttpOp for UploadFile {}

/// Create a file of the workspace from an upload that named a directory of
/// the filesystem, on the path that directory was classed at, the directory
/// as asked and as resolved, the leaf, the window the request names and the
/// upload's transfer tracking.
pub(crate) struct FsCreateUpload(());

impl sealed::Sealed for FsCreateUpload {}

impl TypedOp for FsCreateUpload {
    const ID: OpId = OpId::FsCreateUpload;
    type Input = FsCreateUploadInput;
}

impl sealed::Http for FsCreateUpload {}

impl HttpOp for FsCreateUpload {}

/// Store a window's layout blob in the workspace's session store, on the
/// request's query and its body, the blob.
pub(crate) struct SessionPut(());

impl sealed::Sealed for SessionPut {}

impl TypedOp for SessionPut {
    const ID: OpId = OpId::SessionPut;
    type Input = (crate::routes::sessions::SessionQuery, axum::body::Bytes);
}

impl sealed::Http for SessionPut {}

impl HttpOp for SessionPut {}

/// Delete a window's layout blob from the workspace's session store: for an
/// HTTP request on the request's query, and for a window close of the
/// control socket on a query that names the window and nothing else.
pub(crate) struct SessionDelete(());

impl sealed::Sealed for SessionDelete {}

impl TypedOp for SessionDelete {
    const ID: OpId = OpId::SessionDelete;
    type Input = crate::routes::sessions::SessionQuery;
}

impl sealed::Http for SessionDelete {}

impl HttpOp for SessionDelete {}

impl sealed::Control for SessionDelete {}

impl ControlOp for SessionDelete {}

/// Create a draft with its seeded `draft.md`, on the request's query and its
/// body, which names the seed or is empty.
pub(crate) struct DraftCreate(());

impl sealed::Sealed for DraftCreate {}

impl TypedOp for DraftCreate {
    const ID: OpId = OpId::DraftCreate;
    type Input = (MutationWindowQuery, crate::extract::Bytes);
}

impl sealed::Http for DraftCreate {}

impl HttpOp for DraftCreate {}

/// Create a draft whose primary file is a seeded drawing, on the request's
/// query.
pub(crate) struct DiagramCreate(());

impl sealed::Sealed for DiagramCreate {}

impl TypedOp for DiagramCreate {
    const ID: OpId = OpId::DiagramCreate;
    type Input = MutationWindowQuery;
}

impl sealed::Http for DiagramCreate {}

impl HttpOp for DiagramCreate {}

/// Discard a draft, on the request's query and its body, which names the
/// draft by a file of it or, for a broken draft, by its bare name.
pub(crate) struct DraftDiscard(());

impl sealed::Sealed for DraftDiscard {}

impl TypedOp for DraftDiscard {
    const ID: OpId = OpId::DraftDiscard;
    type Input = (
        MutationWindowQuery,
        crate::routes::drafts::TaggedDraftSourcePayload,
    );
}

impl sealed::Http for DraftDiscard {}

impl HttpOp for DraftDiscard {}

/// Promote a draft into the workspace, on the request's query and its body,
/// which names the draft by a file of it and the target to save it at.
pub(crate) struct PromoteDraft(());

impl sealed::Sealed for PromoteDraft {}

impl TypedOp for PromoteDraft {
    const ID: OpId = OpId::PromoteDraft;
    type Input = (
        MutationWindowQuery,
        crate::routes::drafts::TaggedDraftPromotePayload,
    );
}

impl sealed::Http for PromoteDraft {}

impl HttpOp for PromoteDraft {}

/// Write an uploaded file beside a document of the workspace, on the
/// attachment the request's form named.
pub(crate) struct AttachFile(());

impl sealed::Sealed for AttachFile {}

impl TypedOp for AttachFile {
    const ID: OpId = OpId::AttachFile;
    type Input = crate::path_gate::http::attachments::Attachment;
}

impl sealed::Http for AttachFile {}

impl HttpOp for AttachFile {}

/// Write an uploaded file into a draft under a pin of the draft, on the
/// attachment the request's form named.
pub(crate) struct DraftAttach(());

impl sealed::Sealed for DraftAttach {}

impl TypedOp for DraftAttach {
    const ID: OpId = OpId::DraftAttach;
    type Input = crate::path_gate::http::attachments::Attachment;
}

impl sealed::Http for DraftAttach {}

impl HttpOp for DraftAttach {}

/// Open a document's socket, on the dial's query and the upgrade of its
/// connection.
pub(crate) struct DocSocket(());

impl sealed::Sealed for DocSocket {}

impl TypedOp for DocSocket {
    const ID: OpId = OpId::DocSocket;
    type Input = (
        super::session::doc::DocQuery,
        axum::extract::ws::WebSocketUpgrade,
    );
}

impl sealed::Http for DocSocket {}

impl HttpOp for DocSocket {}

/// Open a drawing's socket, on the dial's query and the upgrade of its
/// connection.
pub(crate) struct SceneSocket(());

impl sealed::Sealed for SceneSocket {}

impl TypedOp for SceneSocket {
    const ID: OpId = OpId::SceneSocket;
    type Input = (
        super::session::scene::SceneQuery,
        axum::extract::ws::WebSocketUpgrade,
    );
}

impl sealed::Http for SceneSocket {}

impl HttpOp for SceneSocket {}

/// Run one exchange of a document's socket over HTTP, on the request's
/// body.
pub(crate) struct DocSync(());

impl sealed::Sealed for DocSync {}

impl TypedOp for DocSync {
    const ID: OpId = OpId::DocSync;
    type Input = super::session::doc::SyncBody;
}

impl sealed::Http for DocSync {}

impl HttpOp for DocSync {}

/// Reset the workspace's storage, on the request's body, which names the
/// mode.
pub(crate) struct StorageReset(());

impl sealed::Sealed for StorageReset {}

impl TypedOp for StorageReset {
    const ID: OpId = OpId::StorageReset;
    type Input = super::lifecycle::storage::ResetBody;
}

impl sealed::Http for StorageReset {}

impl HttpOp for StorageReset {}

/// Import a metadata archive into the workspace, on the archive and the
/// flags the request's multipart body carried, read to its end.
pub(crate) struct MetadataImport(());

impl sealed::Sealed for MetadataImport {}

impl TypedOp for MetadataImport {
    const ID: OpId = OpId::MetadataImport;
    type Input = super::lifecycle::metadata::ImportArchive;
}

impl sealed::Http for MetadataImport {}

impl HttpOp for MetadataImport {}

/// Open a path of the workspace in a window: queue an entry that exists for
/// the window as what it is, or create a missing file and queue that. It
/// runs on the window, what the request's probe found of the path, and the
/// workspace the probe judged it against.
pub(crate) struct OpenPath(());

impl sealed::Sealed for OpenPath {}

impl TypedOp for OpenPath {
    const ID: OpId = OpId::OpenPath;
    type Input = super::control::OpenInput;
}

impl sealed::Http for OpenPath {}

impl HttpOp for OpenPath {}

impl sealed::Control for OpenPath {}

impl ControlOp for OpenPath {}

/// Where an admit was minted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::path_gate) enum Source {
    /// By a route's mint: the table and row of the request, the branch its
    /// resolver took (none for a row of one operation), and the request's
    /// nonce.
    Http {
        table: TenantTable,
        row: RowKey,
        branch: Option<Branch>,
        nonce: Nonce,
    },
    /// By the hosted text adapter, for a call of `tool`: the tool, and the
    /// nonce the adapter drew for the call.
    Mcp { tool: McpTool, nonce: Nonce },
    /// By the control socket's dispatch, for the command it was
    /// dispatching: the command, and the nonce the dispatch drew for it.
    Control {
        command: ControlCommand,
        nonce: Nonce,
    },
}

impl Source {
    /// The nonce of the request, the call or the command the admit was
    /// minted for: what a record of an operation's effect, and a refusal's
    /// log line, name it by.
    pub(in crate::path_gate) fn nonce(&self) -> Nonce {
        match self {
            Self::Http { nonce, .. } | Self::Mcp { nonce, .. } | Self::Control { nonce, .. } => {
                *nonce
            }
        }
    }
}

/// The hosted MCP tools that reach a tenant's workspace through an
/// operation, each through one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::path_gate) enum McpTool {
    /// `read_file`.
    ReadFile,
    /// `write_file`.
    WriteFile,
}

impl McpTool {
    /// The operation the tool's call runs: what [`Admit::verify`] holds an
    /// admit minted for the tool to.
    pub(in crate::path_gate) const fn op(self) -> OpId {
        match self {
            Self::ReadFile => OpId::ReadFile,
            Self::WriteFile => OpId::WriteFile,
        }
    }
}

/// The commands of the control socket that write a tenant's workspace
/// through an operation, each through one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::path_gate) enum ControlCommand {
    /// `cs open` of a path that lies in the workspace.
    Open,
    /// `cs window rm`, where it deletes the saved layout a window that is
    /// gone left behind.
    WindowClose,
    /// `cs terminal team new`, where it writes the team.
    TeamNew,
}

impl ControlCommand {
    /// The operation the command's body runs: what [`Admit::verify`] holds
    /// an admit minted for the command to.
    pub(in crate::path_gate) const fn op(self) -> OpId {
        match self {
            Self::Open => OpId::OpenPath,
            Self::WindowClose => OpId::SessionDelete,
            Self::TeamNew => OpId::WriteTeamConfig,
        }
    }
}

/// The right to run the operation `O` once, on the input bound to it.
///
/// It cannot be cloned, converted into an admit of another operation, or
/// built outside this module tree, and the operation that takes it checks
/// it against its own tenant before anything else ([`Self::verify`]).
pub(crate) struct Admit<O: TypedOp> {
    op: PhantomData<O>,
    source: Source,
    gate: Weak<PathGate>,
    expected: u64,
    input: O::Input,
}

impl<O: HttpOp> Admit<O> {
    /// The admit of the request whose row was `spent`, on `input`: in the
    /// gate and generation of the row's ticket, for the row the ticket was
    /// minted for. The ticket was consumed to build `spent`.
    ///
    /// It is the one way to an HTTP admit. A [`Spent`] is built only where a
    /// [`Row`](super::Row) is consumed, from the context the request's mint
    /// issued it, so no admit names a gate, a generation or a row that a
    /// mint did not put in a ticket.
    pub(in crate::path_gate) fn from_row(spent: Spent, input: O::Input) -> Self {
        let Spent {
            table,
            branch,
            nonce,
            row,
            gate,
            generation,
            ..
        } = spent;
        Self {
            op: PhantomData,
            source: Source::Http {
                table,
                row,
                branch,
                nonce,
            },
            gate,
            expected: generation,
            input,
        }
    }
}

impl<O: McpOp> Admit<O> {
    /// The admit of the hosted call that `call` names, on `input`: in the
    /// gate and the generation of that call's one snapshot of the tenant's
    /// cell, for the tool that was called.
    ///
    /// It is the one way to a hosted admit. A
    /// [`Dispatched`](super::hosted_text::Dispatched) is built only where
    /// the hosted text adapter opens a call, from the snapshot it took for
    /// that call, so no hosted admit names a gate or a generation that no
    /// call's snapshot read.
    pub(in crate::path_gate) fn from_call(
        call: super::hosted_text::Dispatched,
        input: O::Input,
    ) -> Self {
        let super::hosted_text::Dispatched {
            tool,
            nonce,
            gate,
            generation,
            ..
        } = call;
        Self {
            op: PhantomData,
            source: Source::Mcp { tool, nonce },
            gate,
            expected: generation,
            input,
        }
    }
}

impl<O: ControlOp> Admit<O> {
    /// The admit of the command that `dispatched` names, on `input`: in the
    /// gate of the tenant the command was dispatched on, and in the
    /// generation the dispatch read for it.
    ///
    /// It is the one way to a control admit. A
    /// [`Dispatched`](super::control::Dispatched) is built only where the
    /// control socket's dispatch reaches the body of a command that writes,
    /// so no control admit names a gate or a generation that no dispatch
    /// read, and a command its dispatch answers ahead of its body holds
    /// none.
    pub(in crate::path_gate) fn from_dispatch(
        dispatched: super::control::Dispatched,
        input: O::Input,
    ) -> Self {
        let super::control::Dispatched {
            command,
            nonce,
            gate,
            generation,
            ..
        } = dispatched;
        Self {
            op: PhantomData,
            source: Source::Control { command, nonce },
            gate,
            expected: generation,
            input,
        }
    }

    /// What a command body that acts ahead of its operation asks first
    /// ([`Self::check_control_for`]): whether this admit is one `tenant`'s
    /// control dispatch minted, for a command whose operation is `O`. The
    /// admit is only looked at, so the operation it is kept for still
    /// verifies it, and of the tenant only the gate is read: the check
    /// reads no cell and pins no workspace. Any other admit is
    /// [`OpRefused::Identity`], logged as [`Self::verify`] logs its own.
    pub(in crate::path_gate) fn check_control_on(
        &self,
        tenant: &TenantWorkspace,
    ) -> Result<(), OpRefused> {
        let own_gate = std::ptr::eq(self.gate.as_ptr(), Arc::as_ptr(&tenant.gate));
        let names_op = match self.source {
            Source::Control { command, .. } => command.op() == O::ID,
            Source::Http { .. } | Source::Mcp { .. } => false,
        };
        if !own_gate || !names_op {
            tracing::error!(
                op = ?O::ID,
                class = ?O::ID.class(),
                source = ?self.source,
                nonce = self.source.nonce().0,
                own_gate,
                "admit refused: not this tenant's control command, or not this operation's"
            );
            return Err(OpRefused::Identity);
        }
        Ok(())
    }
}

impl<O: TypedOp> Admit<O> {
    /// What an operation does first: check that this admit is `tenant`'s
    /// own and names this operation, and take what it binds.
    ///
    /// The gate comes first: an admit minted by another tenant is refused
    /// whatever else it says. Then the source: an HTTP admit must name a row
    /// of its table whose effect, on the branch it took, runs `O`, a hosted
    /// admit a tool whose operation is `O`, and a control admit a command
    /// whose operation is `O`. Either failure is [`OpRefused::Identity`],
    /// with nothing applied.
    pub(in crate::path_gate) fn verify(
        self,
        tenant: &TenantWorkspace,
    ) -> Result<Admitted<O>, OpRefused> {
        let own_gate = std::ptr::eq(self.gate.as_ptr(), Arc::as_ptr(&tenant.gate));
        let names_op = match self.source {
            Source::Http {
                table, row, branch, ..
            } => {
                let effect =
                    route_authority::row(table.rows(), row.verb, row.path).map(|row| row.3);
                match effect {
                    Some(RouteEffect::Gated(op)) => branch.is_none() && op == O::ID,
                    Some(RouteEffect::Mixed(arms)) => branch.is_some_and(|taken| {
                        arms.iter().any(|Arm(arm, effect)| {
                            *arm == taken
                                && match effect {
                                    ArmEffect::Gated(op) | ArmEffect::Pinned(op) => *op == O::ID,
                                    ArmEffect::External(_)
                                    | ArmEffect::Control
                                    | ArmEffect::Forward
                                    | ArmEffect::Refuse => false,
                                }
                        })
                    }),
                    Some(
                        RouteEffect::Read
                        | RouteEffect::External(_)
                        | RouteEffect::Control
                        | RouteEffect::Static
                        | RouteEffect::HostAdmin,
                    )
                    | None => false,
                }
            }
            Source::Mcp { tool, .. } => tool.op() == O::ID,
            Source::Control { command, .. } => command.op() == O::ID,
        };
        if !own_gate || !names_op {
            tracing::error!(
                op = ?O::ID,
                class = ?O::ID.class(),
                source = ?self.source,
                nonce = self.source.nonce().0,
                own_gate,
                "admit refused: not this tenant's, or not this operation's"
            );
            return Err(OpRefused::Identity);
        }
        #[cfg(test)]
        super::witness::request(self.source, O::ID);
        Ok(Admitted {
            input: self.input,
            expected: self.expected,
            source: self.source,
        })
    }

    /// [`Self::verify`], for an operation that runs its effects through its
    /// tenant's state as well as through `tenant`: what each operation that
    /// takes a state does first. It asks whether `state` is `tenant`'s own
    /// ([`TenantWorkspace::owns_state`]) before anything of the admit is
    /// checked or recorded: an operation handed another tenant's state
    /// would verify its admit against one tenant and reach the workspace,
    /// the registries and the windows of another. Such a state is
    /// [`OpRefused::Identity`], logged once, with nothing applied.
    pub(in crate::path_gate) fn verify_on(
        self,
        tenant: &TenantWorkspace,
        state: &AppState,
    ) -> Result<Admitted<O>, OpRefused> {
        if !tenant.owns_state(state) {
            tracing::error!(
                op = ?O::ID,
                class = ?O::ID.class(),
                source = ?self.source,
                nonce = self.source.nonce().0,
                "admit refused: the state is another tenant's"
            );
            return Err(OpRefused::Identity);
        }
        self.verify(tenant)
    }
}

/// What a verified admit hands its operation: the input bound to it, the
/// generation it was minted in, which every later check of the gate is made
/// against, and where it was minted.
pub(in crate::path_gate) struct Admitted<O: TypedOp> {
    pub(in crate::path_gate) input: O::Input,
    pub(in crate::path_gate) expected: u64,
    /// Where the admit was minted: the row an operation that several rows
    /// run reads its value from, and the nonce of the records tests read.
    pub(in crate::path_gate) source: Source,
}

impl<O: TypedOp> Admitted<O> {
    /// What an entry a route's handler calls asks next, where another
    /// source mints admits of `O` too: `admitted` as it is where a route's
    /// mint made its admit, and [`OpRefused::Identity`] for any other, with
    /// nothing applied. The input an admit binds does not say where it was
    /// minted, so the entry asks here before it reads the input.
    pub(in crate::path_gate) fn from_http(admitted: Self) -> Result<Self, OpRefused> {
        match admitted.source {
            Source::Http { .. } => Ok(admitted),
            Source::Mcp { .. } | Source::Control { .. } => Err(admitted.other_source()),
        }
    }

    /// [`Self::from_http`], for an entry the hosted text adapter calls:
    /// `admitted` as it is where the adapter minted its admit for a call,
    /// and [`OpRefused::Identity`] for any other.
    pub(in crate::path_gate) fn from_mcp(admitted: Self) -> Result<Self, OpRefused> {
        match admitted.source {
            Source::Mcp { .. } => Ok(admitted),
            Source::Http { .. } | Source::Control { .. } => Err(admitted.other_source()),
        }
    }

    /// [`Self::from_http`], for an entry the control socket's dispatch
    /// calls: `admitted` as it is where the dispatch minted its admit for a
    /// command, and [`OpRefused::Identity`] for any other.
    pub(in crate::path_gate) fn from_control(admitted: Self) -> Result<Self, OpRefused> {
        match admitted.source {
            Source::Control { .. } => Ok(admitted),
            Source::Http { .. } | Source::Mcp { .. } => Err(admitted.other_source()),
        }
    }

    /// The refusal of an admit whose source the entry it reached does not
    /// serve, logged as [`Admit::verify`] logs its own.
    fn other_source(&self) -> OpRefused {
        other_source::<O>(&self.source)
    }
}

/// The refusal of an admit of `O` minted by `source`, which the entry it
/// reached does not serve, logged as [`Admit::verify`] logs its own.
fn other_source<O: TypedOp>(source: &Source) -> OpRefused {
    tracing::error!(
        op = ?O::ID,
        class = ?O::ID.class(),
        source = ?source,
        nonce = source.nonce().0,
        "admit refused: minted by a source this entry does not serve"
    );
    OpRefused::Identity
}

/// Why a typed operation did not run. It applied nothing.
#[derive(Debug)]
pub(crate) enum OpRefused {
    /// The admit was not this tenant's, not this operation's on the row,
    /// for the tool or for the command it names, or minted by a source the
    /// entry it reached does not serve, or the operation was handed another
    /// tenant's state: an invariant broken, never a caller's mistake.
    Identity,
    /// The gate is closed, or no longer in the generation the admit was
    /// minted in. The request can be sent again as it was.
    Busy,
    /// The workspace cell is held, empty or being filled again.
    State(StateAccessError),
}

impl IntoResponse for OpRefused {
    fn into_response(self) -> Response {
        match self {
            Self::Identity => crate::error::err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "operation identity mismatch".into(),
            ),
            Self::Busy => crate::error::path_busy_response(),
            Self::State(error) => crate::error::err_state(&error),
        }
    }
}

impl TenantWorkspace {
    /// Run `effect`, the effect of an operation that admits no path, on the
    /// cell as it is, in the generation the operation's admit was minted in:
    /// `expected`, as [`Admit::verify`] handed it over. Every such operation
    /// whose effect is quick and waits for nothing runs it here, after its
    /// `verify` and with nothing of its own between.
    ///
    /// The gate's life is judged first: a gate that is closed, or has left
    /// `expected`, is [`OpRefused::Busy`] whatever state the cell is in.
    /// Then the cell is read without waiting. A held cell is
    /// [`OpRefused::State`], but only once the life is judged again: where
    /// the reset or the import that holds the cell has begun a new
    /// generation since the first look, the admit is stale, and that is
    /// said before the held cell is. With the read guard held the life is
    /// judged a last time, and this answer stands for as long as the guard
    /// does, because a reset and an import close the gate and begin a
    /// generation only under the cell's write guard. An empty cell is
    /// [`OpRefused::State`]. `effect` then runs under the guard, so no reset
    /// or import comes between the last check and the effect: the effect
    /// reaches the workspace and the indexer of the generation its request
    /// was minted in, or it does not run.
    ///
    /// The guard is held across `effect`, which therefore neither blocks nor
    /// awaits. An operation whose effect does either passes an `effect` that
    /// only takes what its work needs out of the cell, so the guard is let
    /// go, and carries `expected` into the work, which is judged against the
    /// gate's life again ([`Self::open_in`]) immediately before it writes.
    pub(in crate::path_gate) fn with_cell_in<T>(
        &self,
        expected: u64,
        effect: impl FnOnce(&WorkspaceCell) -> T,
    ) -> Result<T, OpRefused> {
        #[cfg(test)]
        self.gate.test_witness().step(Step::Verified);
        self.open_in(expected)?;
        #[cfg(test)]
        self.gate.test_witness().step(Step::Judged);
        let Ok(cell) = self.cell.try_read() else {
            self.open_in(expected)?;
            return Err(OpRefused::State(StateAccessError::Busy));
        };
        self.open_in(expected)?;
        let Some(cell) = cell.as_ref() else {
            return Err(OpRefused::State(self.empty_cell()));
        };
        #[cfg(test)]
        self.gate.test_witness().step(Step::Checked);
        Ok(effect(cell))
    }

    /// Whether the gate is open, in the generation `expected`: `Busy`
    /// otherwise. It reads the gate's life and never the cell, so a held
    /// cell cannot hide a generation that moved on.
    ///
    /// An operation that admits no path and whose effect waits, for a
    /// request's body or for a job of its own, asks this again immediately
    /// before the effect, in the job that applies it: what it took out of
    /// the cell ([`Self::with_cell_in`]) says nothing of the gate by then.
    pub(in crate::path_gate) fn open_in(&self, expected: u64) -> Result<(), OpRefused> {
        if self.gate.open_in(expected) {
            Ok(())
        } else {
            Err(OpRefused::Busy)
        }
    }

    /// Whether the gate is in the generation `expected`, open or closed:
    /// `Busy` otherwise. A gate that left `expected` makes a stale sample of
    /// the admit that carries it; one that only closed does not. It reads
    /// the gate's life and never the cell, as [`Self::open_in`] does.
    pub(in crate::path_gate) fn current_in(&self, expected: u64) -> Result<(), OpRefused> {
        let (generation, _open) = self.gate.sampled();
        if generation == expected {
            Ok(())
        } else {
            Err(OpRefused::Busy)
        }
    }
}

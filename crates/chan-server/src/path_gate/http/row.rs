//! What a request carries from its route's mint to its handler, and the
//! extractor that takes it.
//!
//! The mint puts a [`RowContext`] in the request's extensions behind a
//! [`TicketSlot`]. Extensions must be `Clone`, and a ticket must not be: the
//! slot's clones share one cell, and the first [`Row`] extracted from any of
//! them takes the context out, so a request yields its context once.
//!
//! A handler names the row it serves by the endpoint marker of its
//! [`Row<E>`]: extraction refuses a context minted for any other row, or by
//! any other tenant's mint, so the handler's signature, not the request,
//! picks the operation its admit is for. The marker also says what the row
//! holds of its context's ticket, and a row that may run a typed operation
//! holds the ticket itself: consuming the row for an operation
//! ([`Row::admit`], [`Row::admit_arm`], [`Row::by_tenant`]) is the one way
//! to an admit of an HTTP request.
//!
//! A row whose effect has several arms is consumed by its endpoint's
//! resolver ([`Row::resolve`]): the one implementation of
//! [`resolver::Resolver`] for the marker, which only the HTTP side of the
//! path gate can write. The resolver picks the arm from what the handler
//! extracted of the request, and the row lets it out only through an arm
//! its table states: with the admit of the arm's operation, for which the
//! row's ticket is spent ([`Row::admit_arm`]), or, for an arm that runs
//! none, with nothing ([`Row::leave`]).
//!
//! A handler that two tenants mount, one as a row of one operation and the
//! other as a row with no workspace effect, has a resolver too. Its row
//! holds a ticket or none, as its tenant's row is issued one, and the
//! resolver takes it by the tenant it was extracted on
//! ([`Row::by_tenant`]): the operation's admit comes of the row that runs
//! the operation, and of no other.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;

use super::super::op::{
    Admit, ClearScreensaverPin, CreatePath, DeletePath, DiagramCreate, DraftCreate, DraftDiscard,
    HttpOp, ImportContacts, MovePaths, PreflightDecision, PromoteDraft, RequestRebuild,
    ResolveConflict, SetExcludedDirs, SetReports, SetScreensaver, SetScreensaverPin, TransferPaths,
    TypedOp, WriteTeamConfig,
};
#[cfg(feature = "embeddings")]
use super::super::op::{DownloadSemanticModel, SetSemantic, SetSemanticModel};
use super::super::{GateTicket, PathGate};
use crate::route_authority::{ArmEffect, Branch, OpId, RouteEffect, TenantTable, Verb};
use crate::state::AppState;

/// A row of a tenant table, by its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowKey {
    pub(in crate::path_gate) verb: Verb,
    pub(in crate::path_gate) path: &'static str,
}

/// A number no other request of this process holds: what ties a record of
/// the gate's work to the request it was done for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Nonce(pub(in crate::path_gate) u64);

impl Nonce {
    /// The next nonce. It identifies and grants nothing, so a counter is
    /// enough.
    pub(in crate::path_gate) fn draw() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// What a mint issues one request: the table and row it is bound to, the
/// row's effect, the request's nonce, the gate of the mint's tenant, and a
/// ticket where the effect may run a typed operation.
pub(super) struct RowContext {
    pub(super) table: TenantTable,
    pub(super) row: RowKey,
    pub(super) effect: RouteEffect,
    pub(super) nonce: Nonce,
    /// The gate the context was minted for, on every row: what ties a
    /// context to its tenant where it holds no ticket.
    pub(super) gate: Weak<PathGate>,
    pub(super) ticket: Option<GateTicket>,
}

/// How a [`RowContext`] rides in a request's extensions: every clone of the
/// slot shares the one cell.
#[derive(Clone)]
pub(super) struct TicketSlot(Arc<Mutex<Option<RowContext>>>);

impl TicketSlot {
    /// A slot holding `context`.
    pub(super) fn holding(context: RowContext) -> Self {
        Self(Arc::new(Mutex::new(Some(context))))
    }

    /// The context, once: later takes, from this slot or a clone, find none.
    fn take(&self) -> Option<RowContext> {
        // Nothing done under the guard panics, so a poisoned lock holds a
        // whole value.
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

mod sealed {
    use super::{GateTicket, OpId, RowKey, TenantTable};

    /// What ties an endpoint marker to the rows it may extract.
    pub trait Bound {
        /// The rows: one, or one for each tenant that mounts the handler.
        const ROWS: &'static [(TenantTable, RowKey)];
        /// The operation every one of those rows runs, for a marker whose
        /// rows are gated rows of one operation.
        const SINGLE: Option<OpId>;
        /// What a row of the endpoint holds of its context's ticket: the
        /// ticket itself where every one of those rows holds one, nothing
        /// where none of them does, and a ticket or none where the tenants
        /// that mount the handler differ in it.
        type Ticket: Hold;
    }

    /// How a row holds its context's ticket.
    pub trait Hold: Sized + Send + 'static {
        /// `ticket` as the row holds it, or none where the context does not
        /// hold what the endpoint's rows do.
        fn of(ticket: Option<GateTicket>) -> Option<Self>;
    }

    /// The ticket itself: a context with none is not such a row's.
    impl Hold for GateTicket {
        fn of(ticket: Option<GateTicket>) -> Option<Self> {
            ticket
        }
    }

    /// No ticket: a context with one is not such a row's.
    impl Hold for () {
        fn of(ticket: Option<GateTicket>) -> Option<Self> {
            ticket.is_none().then_some(())
        }
    }

    /// A ticket or none, as the row's context has it: extraction has
    /// already held the context to what its row's effect issues.
    impl Hold for Option<GateTicket> {
        fn of(ticket: Option<GateTicket>) -> Option<Self> {
            Some(ticket)
        }
    }
}

/// The marker of one route a handler serves, named by the handler's
/// [`Row<E>`]. Implemented only here and never constructed.
pub(crate) trait Endpoint: sealed::Bound + Sized + 'static {}

/// An endpoint whose rows run one typed operation: its row holds its ticket
/// and is consumed by [`Row::admit`].
pub(crate) trait SingleOp: Endpoint + sealed::Bound<Ticket = GateTicket> {
    /// The operation.
    type Op: HttpOp;
}

/// The seal of [`Resolves`]. The module is visible to the HTTP side of the
/// path gate and to nothing outside it, so a resolver is written there,
/// beside what its arms run, and never by a handler.
pub(super) mod resolver {
    use std::future::Future;

    use super::{Endpoint, Row};

    /// The resolver of an endpoint whose rows have several arms, or
    /// differ by the tenant that mounts them: how a request to one of
    /// them is sent down its arm.
    pub trait Resolver: Endpoint {
        /// What of the request picks the arm, and what the arm runs on.
        type Input;
        /// The arms: one variant each, holding what the handler needs to
        /// answer that arm.
        type Arms;

        /// Pick the arm `input` names and consume `row` for it.
        fn resolve(row: Row<Self>, input: Self::Input) -> impl Future<Output = Self::Arms> + Send;
    }
}

/// An endpoint whose rows have several arms, or differ by the tenant that
/// mounts them: its row is consumed by [`Row::resolve`], which runs the
/// endpoint's resolver. Every marker with a [`resolver::Resolver`] is one,
/// and no other.
pub(crate) trait Resolves: Endpoint + resolver::Resolver {}

impl<E: resolver::Resolver> Resolves for E {}

/// `GET /api/fs/{*path}` on a terminal tenant. None of its arms runs a typed
/// operation, so its row holds no ticket.
pub(crate) struct GetTerminalFsPath(());

impl sealed::Bound for GetTerminalFsPath {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Terminal,
        RowKey {
            verb: Verb::Get,
            path: "/api/fs/{*path}",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = ();
}

impl Endpoint for GetTerminalFsPath {}

/// `GET /api/fs/{*path}` on a workspace tenant. Two of its arms run a typed
/// operation, so its row holds a ticket.
pub(crate) struct GetFsPath(());

impl sealed::Bound for GetFsPath {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Get,
            path: "/api/fs/{*path}",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = GateTicket;
}

impl Endpoint for GetFsPath {}

/// `PUT /api/fs/{*path}` on a workspace tenant. Both of its arms run a typed
/// operation, so its row holds a ticket.
pub(crate) struct PutFsPath(());

impl sealed::Bound for PutFsPath {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Put,
            path: "/api/fs/{*path}",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = GateTicket;
}

impl Endpoint for PutFsPath {}

/// `POST /api/fs/upload` on a workspace tenant. Two of its arms run a typed
/// operation, so its row holds a ticket.
pub(crate) struct PostFsUpload(());

impl sealed::Bound for PostFsUpload {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/fs/upload",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = GateTicket;
}

impl Endpoint for PostFsUpload {}

/// `POST /api/fs/upload` on a terminal tenant. None of its arms runs a typed
/// operation, so its row holds no ticket.
pub(crate) struct PostTerminalFsUpload(());

impl sealed::Bound for PostTerminalFsUpload {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Terminal,
        RowKey {
            verb: Verb::Post,
            path: "/api/fs/upload",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = ();
}

impl Endpoint for PostTerminalFsUpload {}

/// `PUT /api/session` as both tenants mount it: a workspace tenant's row
/// runs a typed operation and holds a ticket, and a terminal tenant's runs
/// none and holds none.
pub(crate) struct PutSession(());

impl sealed::Bound for PutSession {
    const ROWS: &'static [(TenantTable, RowKey)] = &[
        (
            TenantTable::Workspace,
            RowKey {
                verb: Verb::Put,
                path: "/api/session",
            },
        ),
        (
            TenantTable::Terminal,
            RowKey {
                verb: Verb::Put,
                path: "/api/session",
            },
        ),
    ];
    const SINGLE: Option<OpId> = None;
    type Ticket = Option<GateTicket>;
}

impl Endpoint for PutSession {}

/// `DELETE /api/session` as both tenants mount it, as [`PutSession`] is.
pub(crate) struct DeleteSession(());

impl sealed::Bound for DeleteSession {
    const ROWS: &'static [(TenantTable, RowKey)] = &[
        (
            TenantTable::Workspace,
            RowKey {
                verb: Verb::Delete,
                path: "/api/session",
            },
        ),
        (
            TenantTable::Terminal,
            RowKey {
                verb: Verb::Delete,
                path: "/api/session",
            },
        ),
    ];
    const SINGLE: Option<OpId> = None;
    type Ticket = Option<GateTicket>;
}

impl Endpoint for DeleteSession {}

/// `POST /api/open` on a workspace tenant. One of its arms runs a typed
/// operation, so its row holds a ticket.
pub(crate) struct PostOpen(());

impl sealed::Bound for PostOpen {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/open",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = GateTicket;
}

impl Endpoint for PostOpen {}

/// `POST /api/index/rebuild` on a workspace tenant.
pub(crate) struct PostIndexRebuild(());

impl sealed::Bound for PostIndexRebuild {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/index/rebuild",
        },
    )];
    const SINGLE: Option<OpId> = Some(<RequestRebuild as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostIndexRebuild {}

impl SingleOp for PostIndexRebuild {
    type Op = RequestRebuild;
}

/// `DELETE /api/fs/{*path}` on a workspace tenant.
pub(crate) struct DeleteFsPath(());

impl sealed::Bound for DeleteFsPath {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Delete,
            path: "/api/fs/{*path}",
        },
    )];
    const SINGLE: Option<OpId> = Some(<DeletePath as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for DeleteFsPath {}

impl SingleOp for DeleteFsPath {
    type Op = DeletePath;
}

/// `POST /api/fs` on a workspace tenant.
pub(crate) struct PostFs(());

impl sealed::Bound for PostFs {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/fs",
        },
    )];
    const SINGLE: Option<OpId> = Some(<CreatePath as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostFs {}

impl SingleOp for PostFs {
    type Op = CreatePath;
}

/// `POST /api/move` on a workspace tenant.
pub(crate) struct PostMove(());

impl sealed::Bound for PostMove {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/move",
        },
    )];
    const SINGLE: Option<OpId> = Some(<MovePaths as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostMove {}

impl SingleOp for PostMove {
    type Op = MovePaths;
}

/// `POST /api/fs/transfer` on a workspace tenant.
pub(crate) struct PostFsTransfer(());

impl sealed::Bound for PostFsTransfer {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/fs/transfer",
        },
    )];
    const SINGLE: Option<OpId> = Some(<TransferPaths as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostFsTransfer {}

impl SingleOp for PostFsTransfer {
    type Op = TransferPaths;
}

/// `POST /api/session-conflicts/resolve` on a workspace tenant.
pub(crate) struct PostSessionConflictsResolve(());

impl sealed::Bound for PostSessionConflictsResolve {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/session-conflicts/resolve",
        },
    )];
    const SINGLE: Option<OpId> = Some(<ResolveConflict as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostSessionConflictsResolve {}

impl SingleOp for PostSessionConflictsResolve {
    type Op = ResolveConflict;
}

/// `POST /api/contacts/import` on a workspace tenant.
pub(crate) struct PostContactsImport(());

impl sealed::Bound for PostContactsImport {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/contacts/import",
        },
    )];
    const SINGLE: Option<OpId> = Some(<ImportContacts as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostContactsImport {}

impl SingleOp for PostContactsImport {
    type Op = ImportContacts;
}

/// `POST /api/team-config/write` on a workspace tenant.
pub(crate) struct PostTeamConfigWrite(());

impl sealed::Bound for PostTeamConfigWrite {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/team-config/write",
        },
    )];
    const SINGLE: Option<OpId> = Some(<WriteTeamConfig as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostTeamConfigWrite {}

impl SingleOp for PostTeamConfigWrite {
    type Op = WriteTeamConfig;
}

/// `POST /api/index/reports/enable` on a workspace tenant.
pub(crate) struct PostReportsEnable(());

impl sealed::Bound for PostReportsEnable {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/index/reports/enable",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetReports as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostReportsEnable {}

impl SingleOp for PostReportsEnable {
    type Op = SetReports;
}

/// `POST /api/index/reports/disable` on a workspace tenant.
pub(crate) struct PostReportsDisable(());

impl sealed::Bound for PostReportsDisable {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/index/reports/disable",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetReports as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostReportsDisable {}

impl SingleOp for PostReportsDisable {
    type Op = SetReports;
}

/// `PATCH /api/screensaver/state` on a workspace tenant.
pub(crate) struct PatchScreensaverState(());

impl sealed::Bound for PatchScreensaverState {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Patch,
            path: "/api/screensaver/state",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetScreensaver as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PatchScreensaverState {}

impl SingleOp for PatchScreensaverState {
    type Op = SetScreensaver;
}

/// `POST /api/screensaver/pin` on a workspace tenant.
pub(crate) struct PostScreensaverPin(());

impl sealed::Bound for PostScreensaverPin {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/screensaver/pin",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetScreensaverPin as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostScreensaverPin {}

impl SingleOp for PostScreensaverPin {
    type Op = SetScreensaverPin;
}

/// `DELETE /api/screensaver/pin` on a workspace tenant.
pub(crate) struct DeleteScreensaverPin(());

impl sealed::Bound for DeleteScreensaverPin {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Delete,
            path: "/api/screensaver/pin",
        },
    )];
    const SINGLE: Option<OpId> = Some(<ClearScreensaverPin as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for DeleteScreensaverPin {}

impl SingleOp for DeleteScreensaverPin {
    type Op = ClearScreensaverPin;
}

/// `PUT /api/index/excluded-dirs` on a workspace tenant.
pub(crate) struct PutExcludedDirs(());

impl sealed::Bound for PutExcludedDirs {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Put,
            path: "/api/index/excluded-dirs",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetExcludedDirs as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PutExcludedDirs {}

impl SingleOp for PutExcludedDirs {
    type Op = SetExcludedDirs;
}

/// `POST /api/preflight/decision` on a workspace tenant.
pub(crate) struct PostPreflightDecision(());

impl sealed::Bound for PostPreflightDecision {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/preflight/decision",
        },
    )];
    const SINGLE: Option<OpId> = Some(<PreflightDecision as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostPreflightDecision {}

impl SingleOp for PostPreflightDecision {
    type Op = PreflightDecision;
}

/// `POST /api/drafts/new` on a workspace tenant.
pub(crate) struct PostDraftsNew(());

impl sealed::Bound for PostDraftsNew {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/drafts/new",
        },
    )];
    const SINGLE: Option<OpId> = Some(<DraftCreate as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostDraftsNew {}

impl SingleOp for PostDraftsNew {
    type Op = DraftCreate;
}

/// `POST /api/diagrams/new` on a workspace tenant.
pub(crate) struct PostDiagramsNew(());

impl sealed::Bound for PostDiagramsNew {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/diagrams/new",
        },
    )];
    const SINGLE: Option<OpId> = Some(<DiagramCreate as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostDiagramsNew {}

impl SingleOp for PostDiagramsNew {
    type Op = DiagramCreate;
}

/// `POST /api/drafts/discard` on a workspace tenant.
pub(crate) struct PostDraftsDiscard(());

impl sealed::Bound for PostDraftsDiscard {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/drafts/discard",
        },
    )];
    const SINGLE: Option<OpId> = Some(<DraftDiscard as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostDraftsDiscard {}

impl SingleOp for PostDraftsDiscard {
    type Op = DraftDiscard;
}

/// `POST /api/drafts/promote` on a workspace tenant.
pub(crate) struct PostDraftsPromote(());

impl sealed::Bound for PostDraftsPromote {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/drafts/promote",
        },
    )];
    const SINGLE: Option<OpId> = Some(<PromoteDraft as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostDraftsPromote {}

impl SingleOp for PostDraftsPromote {
    type Op = PromoteDraft;
}

/// `POST /api/attachments` on a workspace tenant. Both of its arms run a
/// typed operation, so its row holds a ticket.
pub(crate) struct PostAttachments(());

impl sealed::Bound for PostAttachments {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/attachments",
        },
    )];
    const SINGLE: Option<OpId> = None;
    type Ticket = GateTicket;
}

impl Endpoint for PostAttachments {}

/// `GET /api/doc/ws` on a workspace tenant.
pub(crate) struct GetDocWs(());

impl sealed::Bound for GetDocWs {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Get,
            path: "/api/doc/ws",
        },
    )];
    const SINGLE: Option<OpId> = Some(<super::super::op::DocSocket as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for GetDocWs {}

impl SingleOp for GetDocWs {
    type Op = super::super::op::DocSocket;
}

/// `GET /api/scene/ws` on a workspace tenant.
pub(crate) struct GetSceneWs(());

impl sealed::Bound for GetSceneWs {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Get,
            path: "/api/scene/ws",
        },
    )];
    const SINGLE: Option<OpId> = Some(<super::super::op::SceneSocket as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for GetSceneWs {}

impl SingleOp for GetSceneWs {
    type Op = super::super::op::SceneSocket;
}

/// `POST /api/doc/sync` on a workspace tenant.
pub(crate) struct PostDocSync(());

impl sealed::Bound for PostDocSync {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/doc/sync",
        },
    )];
    const SINGLE: Option<OpId> = Some(<super::super::op::DocSync as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostDocSync {}

impl SingleOp for PostDocSync {
    type Op = super::super::op::DocSync;
}

/// `POST /api/storage/reset` on a workspace tenant.
pub(crate) struct PostStorageReset(());

impl sealed::Bound for PostStorageReset {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/storage/reset",
        },
    )];
    const SINGLE: Option<OpId> = Some(<super::super::op::StorageReset as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostStorageReset {}

impl SingleOp for PostStorageReset {
    type Op = super::super::op::StorageReset;
}

/// `POST /api/metadata/import` on a workspace tenant.
pub(crate) struct PostMetadataImport(());

impl sealed::Bound for PostMetadataImport {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/metadata/import",
        },
    )];
    const SINGLE: Option<OpId> = Some(<super::super::op::MetadataImport as TypedOp>::ID);
    type Ticket = GateTicket;
}

impl Endpoint for PostMetadataImport {}

impl SingleOp for PostMetadataImport {
    type Op = super::super::op::MetadataImport;
}

/// `POST /api/index/semantic/enable` on a workspace tenant.
#[cfg(feature = "embeddings")]
pub(crate) struct PostSemanticEnable(());

#[cfg(feature = "embeddings")]
impl sealed::Bound for PostSemanticEnable {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/index/semantic/enable",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetSemantic as TypedOp>::ID);
    type Ticket = GateTicket;
}

#[cfg(feature = "embeddings")]
impl Endpoint for PostSemanticEnable {}

#[cfg(feature = "embeddings")]
impl SingleOp for PostSemanticEnable {
    type Op = SetSemantic;
}

/// `POST /api/index/semantic/disable` on a workspace tenant.
#[cfg(feature = "embeddings")]
pub(crate) struct PostSemanticDisable(());

#[cfg(feature = "embeddings")]
impl sealed::Bound for PostSemanticDisable {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/index/semantic/disable",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetSemantic as TypedOp>::ID);
    type Ticket = GateTicket;
}

#[cfg(feature = "embeddings")]
impl Endpoint for PostSemanticDisable {}

#[cfg(feature = "embeddings")]
impl SingleOp for PostSemanticDisable {
    type Op = SetSemantic;
}

/// `POST /api/index/semantic/download` on a workspace tenant.
#[cfg(feature = "embeddings")]
pub(crate) struct PostSemanticDownload(());

#[cfg(feature = "embeddings")]
impl sealed::Bound for PostSemanticDownload {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Post,
            path: "/api/index/semantic/download",
        },
    )];
    const SINGLE: Option<OpId> = Some(<DownloadSemanticModel as TypedOp>::ID);
    type Ticket = GateTicket;
}

#[cfg(feature = "embeddings")]
impl Endpoint for PostSemanticDownload {}

#[cfg(feature = "embeddings")]
impl SingleOp for PostSemanticDownload {
    type Op = DownloadSemanticModel;
}

/// `PATCH /api/index/semantic/model` on a workspace tenant.
#[cfg(feature = "embeddings")]
pub(crate) struct PatchSemanticModel(());

#[cfg(feature = "embeddings")]
impl sealed::Bound for PatchSemanticModel {
    const ROWS: &'static [(TenantTable, RowKey)] = &[(
        TenantTable::Workspace,
        RowKey {
            verb: Verb::Patch,
            path: "/api/index/semantic/model",
        },
    )];
    const SINGLE: Option<OpId> = Some(<SetSemanticModel as TypedOp>::ID);
    type Ticket = GateTicket;
}

#[cfg(feature = "embeddings")]
impl Endpoint for PatchSemanticModel {}

#[cfg(feature = "embeddings")]
impl SingleOp for PatchSemanticModel {
    type Op = SetSemanticModel;
}

/// The context of the request, taken from its slot: what a handler of the
/// endpoint `E` extracts first and consumes to act on its row. It keeps the
/// context's ticket as `E`'s rows hold it, the row's key and effect, and
/// the state of the tenant it was extracted on.
///
/// Extraction answers 500 `unticketed` unless the request passed the mint of
/// one of `E`'s rows on this tenant and its context is still there to take.
pub(crate) struct Row<E: Endpoint> {
    table: TenantTable,
    row: RowKey,
    effect: RouteEffect,
    nonce: Nonce,
    ticket: E::Ticket,
    state: Arc<AppState>,
}

impl<E: Endpoint> FromRequestParts<Arc<AppState>> for Row<E> {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let slot = parts.extensions.remove::<TicketSlot>();
        let Some(context) = slot.and_then(|slot| slot.take()) else {
            return Err(unticketed("the request holds no context"));
        };
        let RowContext {
            table,
            row,
            effect,
            nonce,
            gate,
            ticket,
        } = context;
        let own = |minted_for: &Weak<PathGate>| {
            std::ptr::eq(minted_for.as_ptr(), Arc::as_ptr(&state.workspace.gate))
        };
        // Every context is its tenant's own, a ticket in it or not.
        if !own(&gate) {
            return Err(unticketed("the context is another tenant's"));
        }
        if !E::ROWS.contains(&(table, row)) {
            return Err(unticketed("the context is another row's"));
        }
        // Whatever the endpoint holds, a context holds a ticket exactly
        // where its row's effect may run a typed operation.
        if ticket.is_some() != effect.ticketed() {
            return Err(unticketed(
                "the context's ticket is not what its row's effect issues",
            ));
        }
        if let Some(ticket) = &ticket {
            if !own(&ticket.binding.gate) || ticket.row != row {
                return Err(unticketed(
                    "the ticket is another tenant's or another row's",
                ));
            }
        }
        if let Some(op) = E::SINGLE {
            if effect != RouteEffect::Gated(op) {
                return Err(unticketed("the row does not run the endpoint's operation"));
            }
        }
        let Some(ticket) = <E::Ticket as sealed::Hold>::of(ticket) else {
            return Err(unticketed(
                "the context does not hold what the endpoint's rows hold",
            ));
        };
        Ok(Self {
            table,
            row,
            effect,
            nonce,
            ticket,
            state: Arc::clone(state),
        })
    }
}

/// The answer to a handler whose request holds no context it may take.
fn unticketed(why: &'static str) -> Response {
    tracing::error!(why, "row extraction refused");
    crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, "unticketed".into())
}

impl<E: Resolves> Row<E> {
    /// The arm of the row's request on `input`, what the handler extracted
    /// of the request: picked by the endpoint's resolver, which the marker
    /// fixes and the handler cannot choose, and to which the row is handed
    /// whole. The row is consumed: a request is resolved once.
    ///
    /// The arms of every endpoint include one, `Refused`, that holds an
    /// answer and nothing to run: a resolver answers it where it sends the
    /// request down no arm, as when the row refused the way out the
    /// resolver took.
    pub(crate) async fn resolve(self, input: E::Input) -> E::Arms {
        E::resolve(self, input).await
    }

    /// The state of the tenant the row was extracted on, for what a
    /// resolver must read of the tenant to pick an arm.
    pub(in crate::path_gate) fn state(&self) -> &Arc<AppState> {
        &self.state
    }

    /// Consume the row for `branch`, an arm that runs no typed operation:
    /// work outside the tenant's workspace, work on no workspace state, a
    /// request handed to the host, or a refusal. The row's ticket, where it
    /// holds one, is dropped unspent: such an arm has no admit.
    ///
    /// Refused, 500 `unclassified branch`, where the row's effect states no
    /// arm for `branch`, or states one that runs a typed operation: the
    /// resolver took a way out its row does not have.
    pub(in crate::path_gate) fn leave(self, branch: Branch) -> Result<(), Box<Response>> {
        let leaves = match self.effect.arm(branch) {
            Some(
                ArmEffect::External(_)
                | ArmEffect::Control
                | ArmEffect::Forward
                | ArmEffect::Refuse,
            ) => true,
            Some(ArmEffect::Gated(_) | ArmEffect::Pinned(_)) | None => false,
        };
        if !leaves {
            return Err(Box::new(unclassified_branch(
                self.table, self.row, branch, self.nonce,
            )));
        }
        #[cfg(test)]
        self.record_branch(branch);
        Ok(())
    }
}

/// The answer to a resolver that took a way out of its row for a branch the
/// row has no such arm for.
fn unclassified_branch(table: TenantTable, row: RowKey, branch: Branch, nonce: Nonce) -> Response {
    tracing::error!(
        ?table,
        verb = ?row.verb,
        path = row.path,
        ?branch,
        nonce = nonce.0,
        "row consumed for a branch that is no such arm of it"
    );
    crate::error::err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "unclassified branch".into(),
    )
}

/// A row, consumed: what [`Row::admit`], [`Row::admit_arm`] and
/// [`Row::by_tenant`] hand over for the admit, with what the row's ticket
/// held, which is consumed for it. Only this module builds one, its last
/// field being private to it, and only from a row it extracted, so an
/// admit of an HTTP request is always made from the ticket that request's
/// mint issued.
pub(in crate::path_gate) struct Spent {
    pub(in crate::path_gate) table: TenantTable,
    /// The branch the row's resolver took; none for a row of one operation.
    pub(in crate::path_gate) branch: Option<Branch>,
    pub(in crate::path_gate) nonce: Nonce,
    /// The row the ticket was minted for.
    pub(in crate::path_gate) row: RowKey,
    /// The gate the ticket was minted at.
    pub(in crate::path_gate) gate: Weak<PathGate>,
    /// The generation the ticket was minted in.
    pub(in crate::path_gate) generation: u64,
    _built_here: (),
}

impl<E: SingleOp> Row<E> {
    /// The admit of the row's operation on `input`, what of the request the
    /// operation runs on. The row and its ticket are consumed: a request
    /// admits once.
    pub(crate) fn admit(self, input: <E::Op as TypedOp>::Input) -> Admit<E::Op> {
        let GateTicket { binding, row } = self.ticket;
        Admit::from_row(
            Spent {
                table: self.table,
                branch: None,
                nonce: self.nonce,
                row,
                gate: binding.gate,
                generation: binding.generation,
                _built_here: (),
            },
            input,
        )
    }
}

impl<E: Resolves + sealed::Bound<Ticket = GateTicket>> Row<E> {
    /// The admit of the operation `O` on `input`, for `branch`, an arm of
    /// the row that runs `O`: the admit names the branch, and `input` is
    /// what of the request the operation runs on. The row and its ticket
    /// are consumed: a request admits once, down one arm.
    ///
    /// Refused, 500 `unclassified branch`, where the row's effect states no
    /// arm for `branch`, states one that runs no typed operation, or states
    /// one that runs another operation than `O`: the resolver took a way
    /// out its row does not have, and the ticket is dropped unspent.
    pub(in crate::path_gate) fn admit_arm<O: HttpOp>(
        self,
        branch: Branch,
        input: O::Input,
    ) -> Result<Admit<O>, Box<Response>> {
        let admits = match self.effect.arm(branch) {
            Some(ArmEffect::Gated(op) | ArmEffect::Pinned(op)) => op == O::ID,
            Some(
                ArmEffect::External(_)
                | ArmEffect::Control
                | ArmEffect::Forward
                | ArmEffect::Refuse,
            )
            | None => false,
        };
        if !admits {
            return Err(Box::new(unclassified_branch(
                self.table, self.row, branch, self.nonce,
            )));
        }
        #[cfg(test)]
        self.record_branch(branch);
        let GateTicket { binding, row } = self.ticket;
        Ok(Admit::from_row(
            Spent {
                table: self.table,
                branch: Some(branch),
                nonce: self.nonce,
                row,
                gate: binding.gate,
                generation: binding.generation,
                _built_here: (),
            },
            input,
        ))
    }
}

/// The arms of an endpoint that a workspace tenant mounts as a row of the
/// operation `O` and a terminal tenant as a row with no workspace effect:
/// the sum of both tenants' rows.
pub(crate) enum ByTenant<O: HttpOp> {
    /// The workspace tenant's row: the operation's admit, on the input.
    Workspace(Admit<O>),
    /// The terminal tenant's row: the input, back in the handler's hands.
    Terminal(O::Input),
    /// The row is neither: its answer.
    Refused(Response),
}

impl<E: Resolves + sealed::Bound<Ticket = Option<GateTicket>>> Row<E> {
    /// Consume the row as the tenant it was extracted on mounts it. A row
    /// whose effect is the operation `O` gives the admit of `O` on `input`,
    /// made from the row's ticket as [`Row::admit`] makes it. A row with no
    /// workspace effect, which holds no ticket, gives `input` back.
    ///
    /// The two are rows of two tables and not arms of one row, so no branch
    /// is taken and none is recorded.
    ///
    /// Refused, 500 `unclassified branch`, where the row is neither: its
    /// effect is another operation, or a kind of effect this way out does
    /// not serve. A ticket the row holds is then dropped unspent.
    pub(in crate::path_gate) fn by_tenant<O: HttpOp>(self, input: O::Input) -> ByTenant<O> {
        match (self.effect, self.ticket) {
            (RouteEffect::Gated(op), Some(GateTicket { binding, row })) if op == O::ID => {
                ByTenant::Workspace(Admit::from_row(
                    Spent {
                        table: self.table,
                        branch: None,
                        nonce: self.nonce,
                        row,
                        gate: binding.gate,
                        generation: binding.generation,
                        _built_here: (),
                    },
                    input,
                ))
            }
            (RouteEffect::Control, None) => ByTenant::Terminal(input),
            (
                RouteEffect::Gated(_)
                | RouteEffect::Mixed(_)
                | RouteEffect::Read
                | RouteEffect::External(_)
                | RouteEffect::Control
                | RouteEffect::Static
                | RouteEffect::HostAdmin,
                _,
            ) => ByTenant::Refused(unclassified_tenant(self.table, self.row, O::ID, self.nonce)),
        }
    }
}

/// The answer to a resolver that took its row by tenant for `op` where the
/// row neither runs `op` nor is a row with no workspace effect.
fn unclassified_tenant(table: TenantTable, row: RowKey, op: OpId, nonce: Nonce) -> Response {
    tracing::error!(
        ?table,
        verb = ?row.verb,
        path = row.path,
        ?op,
        nonce = nonce.0,
        "row taken by tenant that neither runs the operation nor has no workspace effect"
    );
    crate::error::err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "unclassified branch".into(),
    )
}

#[cfg(test)]
impl<E: Endpoint> Row<E> {
    /// Note in the tenant's witness log that the row is consumed for
    /// `branch`. Both ways out of a row with several arms write it, each
    /// once the row's table has said the branch is an arm that goes that
    /// way.
    fn record_branch(&self, branch: Branch) {
        use super::super::witness::BranchRecord;

        self.state
            .workspace
            .gate
            .test_witness()
            .branch(BranchRecord {
                table: self.table,
                verb: self.row.verb,
                path: self.row.path,
                branch,
                nonce: self.nonce,
            });
    }
}

#[cfg(test)]
impl<E: Endpoint + sealed::Bound<Ticket = GateTicket>> Row<E> {
    /// The row of `E` as a request to `state`'s tenant holds it once the
    /// row's mint has issued its context and the extractor has taken it: the
    /// endpoint's one row with the effect its table states, a fresh nonce,
    /// and a ticket of the tenant's own gate in the generation the gate is
    /// in now. It serves the tests that call a handler as a plain function,
    /// where no router mints for them.
    pub(crate) fn test_minted(state: &Arc<AppState>) -> Self {
        let &[(table, row)] = E::ROWS else {
            panic!("a test mint serves an endpoint of one row");
        };
        let effect = crate::route_authority::row(table.rows(), row.verb, row.path)
            .expect("the endpoint's row is a row of its table")
            .3;
        let gate = &state.workspace.gate;
        let (generation, _open) = gate.sampled();
        Self {
            table,
            row,
            effect,
            nonce: Nonce::draw(),
            ticket: GateTicket::mint(Arc::downgrade(gate), generation, row),
            state: Arc::clone(state),
        }
    }
}

#[cfg(test)]
impl<E: Endpoint + sealed::Bound<Ticket = Option<GateTicket>>> Row<E> {
    /// The row of `E` on `table` as a request to `state`'s tenant holds it
    /// once that row's mint has issued its context and the extractor has
    /// taken it: the effect the table states, a fresh nonce, and, where the
    /// effect may run a typed operation, a ticket of the tenant's own gate
    /// in the generation the gate is in now. It serves the tests that call
    /// a handler both tenants mount as a plain function, where no router
    /// mints for them.
    pub(crate) fn test_minted_on(state: &Arc<AppState>, table: TenantTable) -> Self {
        let Some(&(_, row)) = E::ROWS.iter().find(|(of, _)| *of == table) else {
            panic!("the endpoint has no row on {table:?}");
        };
        let effect = crate::route_authority::row(table.rows(), row.verb, row.path)
            .expect("the endpoint's row is a row of its table")
            .3;
        let gate = &state.workspace.gate;
        let ticket = effect.ticketed().then(|| {
            let (generation, _open) = gate.sampled();
            GateTicket::mint(Arc::downgrade(gate), generation, row)
        });
        Self {
            table,
            row,
            effect,
            nonce: Nonce::draw(),
            ticket,
            state: Arc::clone(state),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::any::TypeId;

    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::http::{Extensions, HeaderMap};
    use axum::response::IntoResponse;
    use tower::ServiceExt;

    use super::super::super::op::{ReadDraft, ReadFile, SessionDelete, Source};
    use super::super::super::witness::BranchRecord;
    use super::super::files::{GetFsPathInput, ReadFileInput, ReadFileQuery};
    use super::super::test_support::issued;
    use super::super::Assembly;
    use super::*;
    use crate::route_authority::{self, RouteRow};
    use crate::routes::sessions::SessionQuery;
    use crate::state::test_support::make_test_state;

    /// What a marker's row holds of its context's ticket.
    enum Holds {
        /// The ticket itself.
        Ticket,
        /// Nothing.
        Nothing,
        /// A ticket or none, as the context has it.
        Either,
    }

    /// What one endpoint marker claims: its rows, the one operation they
    /// run, what its row holds of a ticket, and whether a resolver answers
    /// its rows.
    struct Claim {
        name: &'static str,
        rows: &'static [(TenantTable, RowKey)],
        single: Option<OpId>,
        holds: Holds,
        resolves: bool,
    }

    fn claim<E: Endpoint>(name: &'static str) -> Claim {
        let held = TypeId::of::<E::Ticket>();
        let holds = if held == TypeId::of::<GateTicket>() {
            Holds::Ticket
        } else if held == TypeId::of::<()>() {
            Holds::Nothing
        } else if held == TypeId::of::<Option<GateTicket>>() {
            Holds::Either
        } else {
            panic!("{name} holds what no row holds of a ticket");
        };
        Claim {
            name,
            rows: E::ROWS,
            single: E::SINGLE,
            holds,
            resolves: false,
        }
    }

    /// The claim of a marker with a resolver.
    fn resolving<E: Resolves>(name: &'static str) -> Claim {
        Claim {
            resolves: true,
            ..claim::<E>(name)
        }
    }

    /// Every endpoint marker this module declares. A new marker is added
    /// here, or to the list below for the rows its table holds only with
    /// the `embeddings` feature.
    fn declared() -> Vec<Claim> {
        let mut declared = vec![
            claim::<PostIndexRebuild>("PostIndexRebuild"),
            claim::<DeleteFsPath>("DeleteFsPath"),
            claim::<PostFs>("PostFs"),
            claim::<PostMove>("PostMove"),
            claim::<PostFsTransfer>("PostFsTransfer"),
            claim::<PostSessionConflictsResolve>("PostSessionConflictsResolve"),
            claim::<PostContactsImport>("PostContactsImport"),
            claim::<PostTeamConfigWrite>("PostTeamConfigWrite"),
            resolving::<GetTerminalFsPath>("GetTerminalFsPath"),
            resolving::<GetFsPath>("GetFsPath"),
            resolving::<PutFsPath>("PutFsPath"),
            resolving::<PostFsUpload>("PostFsUpload"),
            resolving::<PostTerminalFsUpload>("PostTerminalFsUpload"),
            resolving::<PutSession>("PutSession"),
            resolving::<DeleteSession>("DeleteSession"),
            resolving::<PostOpen>("PostOpen"),
            claim::<PostReportsEnable>("PostReportsEnable"),
            claim::<PostReportsDisable>("PostReportsDisable"),
            claim::<PatchScreensaverState>("PatchScreensaverState"),
            claim::<PostScreensaverPin>("PostScreensaverPin"),
            claim::<DeleteScreensaverPin>("DeleteScreensaverPin"),
            claim::<PutExcludedDirs>("PutExcludedDirs"),
            claim::<PostPreflightDecision>("PostPreflightDecision"),
            claim::<PostDraftsNew>("PostDraftsNew"),
            claim::<PostDiagramsNew>("PostDiagramsNew"),
            claim::<PostDraftsDiscard>("PostDraftsDiscard"),
            claim::<PostDraftsPromote>("PostDraftsPromote"),
            resolving::<PostAttachments>("PostAttachments"),
            claim::<GetDocWs>("GetDocWs"),
            claim::<GetSceneWs>("GetSceneWs"),
            claim::<PostDocSync>("PostDocSync"),
            claim::<PostStorageReset>("PostStorageReset"),
            claim::<PostMetadataImport>("PostMetadataImport"),
        ];
        declared.extend(declared_with_embeddings());
        declared
    }

    /// The markers of the rows the table holds only with the `embeddings`
    /// feature: none in a build without it.
    fn declared_with_embeddings() -> Vec<Claim> {
        #[cfg(not(feature = "embeddings"))]
        let declared = Vec::new();
        #[cfg(feature = "embeddings")]
        let declared = vec![
            claim::<PostSemanticEnable>("PostSemanticEnable"),
            claim::<PostSemanticDisable>("PostSemanticDisable"),
            claim::<PostSemanticDownload>("PostSemanticDownload"),
            claim::<PatchSemanticModel>("PatchSemanticModel"),
        ];
        declared
    }

    fn table_row(table: TenantTable, key: RowKey) -> Option<&'static RouteRow> {
        route_authority::row(table.rows(), key.verb, key.path)
    }

    /// Whether `effects` are the rows of one handler as two tenants mount
    /// it, which its resolver takes by tenant: the workspace's row of one
    /// operation and the terminal's row with no workspace effect.
    fn of_two_tenants(effects: &[(TenantTable, RouteEffect)]) -> bool {
        matches!(
            effects,
            [
                (TenantTable::Workspace, RouteEffect::Gated(_)),
                (TenantTable::Terminal, RouteEffect::Control)
            ] | [
                (TenantTable::Terminal, RouteEffect::Control),
                (TenantTable::Workspace, RouteEffect::Gated(_))
            ]
        )
    }

    /// Each declared marker claims rows its table holds, and no row is
    /// claimed by two markers. A marker of one operation claims rows whose
    /// effect is that gated operation. A marker's row holds the ticket
    /// itself where a request to every one of its rows is issued one,
    /// nothing where a request to none of them is, and a ticket or none
    /// only where its rows differ in it. A marker with a resolver claims
    /// rows of several arms each, or the two rows of one handler on two
    /// tenants.
    #[test]
    fn every_declared_endpoint_claims_rows_of_its_operation() {
        let declared = declared();
        assert!(!declared.is_empty());
        let mut claimed = Vec::new();
        for Claim {
            name,
            rows,
            single,
            holds,
            resolves,
        } in declared
        {
            assert!(!rows.is_empty(), "{name} claims no row");
            let mut effects = Vec::new();
            for &(table, key) in rows {
                let Some(row) = table_row(table, key) else {
                    panic!("{name} claims {key:?}, which {table:?} does not hold");
                };
                if let Some(op) = single {
                    assert_eq!(
                        row.3,
                        RouteEffect::Gated(op),
                        "{name}: {key:?} of {table:?} does not run {op:?}"
                    );
                    assert!(row.3.ticketed(), "{name}: {key:?} holds no ticket");
                }
                assert!(
                    !claimed.contains(&(table, key)),
                    "{key:?} of {table:?} is claimed twice"
                );
                claimed.push((table, key));
                effects.push((table, row.3));
            }
            let issued = effects
                .iter()
                .filter(|(_, effect)| effect.ticketed())
                .count();
            match holds {
                Holds::Ticket => assert_eq!(
                    issued,
                    effects.len(),
                    "{name} holds a ticket that a request to one of its rows is not issued"
                ),
                Holds::Nothing => assert_eq!(
                    issued, 0,
                    "{name} holds nothing of a ticket that a request to one of its rows is issued"
                ),
                Holds::Either => assert!(
                    0 < issued && issued < effects.len(),
                    "{name} holds a ticket or none, and its rows do not differ in it"
                ),
            }
            if resolves {
                let several_arms = effects
                    .iter()
                    .all(|(_, effect)| matches!(effect, RouteEffect::Mixed(_)));
                assert!(
                    several_arms || of_two_tenants(&effects),
                    "{name} has a resolver, and its rows neither have several arms each nor are \
                     one handler's on two tenants"
                );
            }
        }
    }

    const REBUILD: &str = "/api/index/rebuild";
    const SESSION: &str = "/api/session";

    /// The extensions of a request to `verb` on `path`, as the row's own
    /// mint leaves them for the handler.
    async fn minted_extensions(
        state: &Arc<AppState>,
        table: TenantTable,
        verb: Verb,
        path: &'static str,
    ) -> Extensions {
        let (seen, minted) = tokio::sync::oneshot::channel();
        let seen = Arc::new(Mutex::new(Some(seen)));
        let capture = move |request: Request| {
            let seen = Arc::clone(&seen);
            async move {
                let seen = seen.lock().unwrap().take().expect("one request");
                let _ = seen.send(request.extensions().clone());
            }
        };
        let mut assembly = Assembly::new(&state.workspace, table);
        let (method, router) = match verb {
            Verb::Post => ("POST", assembly.post(path, capture)),
            Verb::Put => ("PUT", assembly.put(path, capture)),
            other => panic!("no capture route for {other:?}"),
        };
        let response = router
            .with_state(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router");
        assert_eq!(response.status(), StatusCode::OK);
        minted.await.expect("the handler saw the request")
    }

    async fn extract<E: Endpoint>(
        extensions: Extensions,
        state: &Arc<AppState>,
    ) -> Result<Row<E>, StatusCode> {
        let (mut parts, ()) = axum::http::Request::new(()).into_parts();
        parts.extensions = extensions;
        Row::<E>::from_request_parts(&mut parts, state)
            .await
            .map_err(|refusal| refusal.status())
    }

    /// A minted request's extensions, cloned, still yield one context: the
    /// clone shares the cell the original's extraction emptied.
    #[tokio::test]
    async fn a_cloned_request_yields_its_context_once() {
        let state = make_test_state(false);
        let original = minted_extensions(&state, TenantTable::Workspace, Verb::Post, REBUILD).await;
        let clone = original.clone();
        let first = extract::<PostIndexRebuild>(original, &state).await;
        let second = extract::<PostIndexRebuild>(clone, &state).await;
        assert!(first.is_ok(), "the first extraction takes the context");
        assert_eq!(
            second.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "the clone's cell is empty"
        );

        // The other order: the clone takes it, and the original finds none.
        let original = minted_extensions(&state, TenantTable::Workspace, Verb::Post, REBUILD).await;
        let clone = original.clone();
        assert!(extract::<PostIndexRebuild>(clone, &state).await.is_ok());
        assert_eq!(
            extract::<PostIndexRebuild>(original, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
    }

    /// Extraction refuses a request with no slot, a context minted for
    /// another row, and a context another tenant's mint issued, whether it
    /// holds a ticket or, as a terminal tenant's rows do, none.
    #[tokio::test]
    async fn extraction_refuses_what_is_not_its_rows_context_on_its_tenant() {
        let state = make_test_state(false);
        assert_eq!(
            extract::<PostIndexRebuild>(Extensions::new(), &state)
                .await
                .err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "no slot"
        );
        let other_row = minted_extensions(
            &state,
            TenantTable::Workspace,
            Verb::Post,
            "/api/storage/reset",
        )
        .await;
        assert_eq!(
            extract::<PostIndexRebuild>(other_row, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "another row's context"
        );
        let other_tenant = make_test_state(false);
        let foreign =
            minted_extensions(&other_tenant, TenantTable::Workspace, Verb::Post, REBUILD).await;
        assert_eq!(
            extract::<PostIndexRebuild>(foreign, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "another tenant's ticket"
        );
        let own = minted_extensions(&state, TenantTable::Workspace, Verb::Post, REBUILD).await;
        assert!(extract::<PostIndexRebuild>(own, &state).await.is_ok());

        // A row with no ticket is its tenant's by its context alone.
        let foreign =
            minted_extensions(&other_tenant, TenantTable::Terminal, Verb::Put, SESSION).await;
        assert_eq!(
            extract::<PutSession>(foreign, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "another tenant's context, with no ticket in it"
        );
        let own = minted_extensions(&state, TenantTable::Terminal, Verb::Put, SESSION).await;
        let Ok(row) = extract::<PutSession>(own, &state).await else {
            panic!("the tenant's own context, with no ticket in it, is taken");
        };
        assert!(row.ticket.is_none(), "the terminal's row holds no ticket");
    }

    /// A context of a row whose effect may run a typed operation is refused
    /// where it holds no ticket, whatever the endpoint's rows hold. A mint
    /// issues such a context only once its tenant's gate is gone, and
    /// another tenant then refuses it as not its own, so this test builds
    /// the context itself, with the extracting tenant's own gate in it.
    #[tokio::test]
    async fn a_context_of_a_ticketed_row_with_no_ticket_is_refused() {
        let state = make_test_state(false);
        let row = RowKey {
            verb: Verb::Put,
            path: SESSION,
        };
        let effect = table_row(TenantTable::Workspace, row)
            .expect("the workspace table holds the row")
            .3;
        assert!(effect.ticketed());
        let mut ticketless = Extensions::new();
        ticketless.insert(TicketSlot::holding(RowContext {
            table: TenantTable::Workspace,
            row,
            effect,
            nonce: Nonce::draw(),
            gate: Arc::downgrade(&state.workspace.gate),
            ticket: None,
        }));
        assert_eq!(
            extract::<PutSession>(ticketless, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "a ticketed row's context with no ticket"
        );

        // The same row's context as its mint issues it, ticket and all.
        let minted = minted_extensions(&state, TenantTable::Workspace, Verb::Put, SESSION).await;
        let Ok(row) = extract::<PutSession>(minted, &state).await else {
            panic!("the row's own minted context is taken");
        };
        assert!(row.ticket.is_some(), "the workspace's row holds its ticket");
    }

    /// A context of a row whose effect runs no typed operation is refused
    /// where it holds a ticket, though the endpoint's rows hold a ticket or
    /// none: extraction itself refuses it, before any way out of the row
    /// could. No mint issues such a context, so this test builds it itself:
    /// the terminal's session row, with a ticket of the extracting tenant's
    /// own gate, minted for that very row in the gate's present generation.
    #[tokio::test]
    async fn a_context_of_a_row_that_runs_no_operation_with_a_ticket_is_refused() {
        let state = make_test_state(false);
        let row = RowKey {
            verb: Verb::Put,
            path: SESSION,
        };
        let effect = table_row(TenantTable::Terminal, row)
            .expect("the terminal table holds the row")
            .3;
        assert!(!effect.ticketed());
        let gate = &state.workspace.gate;
        let context = |ticket: Option<GateTicket>| {
            let mut extensions = Extensions::new();
            extensions.insert(TicketSlot::holding(RowContext {
                table: TenantTable::Terminal,
                row,
                effect,
                nonce: Nonce::draw(),
                gate: Arc::downgrade(gate),
                ticket,
            }));
            extensions
        };
        let (generation, _open) = gate.sampled();
        let stray = GateTicket::mint(Arc::downgrade(gate), generation, row);
        let refused = extract::<PutSession>(context(Some(stray)), &state).await;
        assert_eq!(
            refused.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "a ticket in the context of a row that is issued none"
        );

        // The same context with no ticket in it is the row's own.
        let Ok(row) = extract::<PutSession>(context(None), &state).await else {
            panic!("the row's context, with no ticket in it, is taken");
        };
        assert!(row.ticket.is_none(), "the terminal's row holds no ticket");
    }

    /// `PUT /api/session` as both tenants mount it, declared here, for one
    /// test alone, as a row that holds no ticket: the terminal's is one, and
    /// the workspace's is not.
    struct TicketlessSession(());

    impl sealed::Bound for TicketlessSession {
        const ROWS: &'static [(TenantTable, RowKey)] = &[
            (
                TenantTable::Workspace,
                RowKey {
                    verb: Verb::Put,
                    path: SESSION,
                },
            ),
            (
                TenantTable::Terminal,
                RowKey {
                    verb: Verb::Put,
                    path: SESSION,
                },
            ),
        ];
        const SINGLE: Option<OpId> = None;
        type Ticket = ();
    }

    impl Endpoint for TicketlessSession {}

    /// An endpoint whose rows hold no ticket takes a context that holds
    /// none and refuses one that holds a ticket: no handler drops a ticket
    /// its row was issued by declaring that the row holds nothing.
    #[tokio::test]
    async fn an_endpoint_that_holds_no_ticket_refuses_a_context_with_one() {
        let state = make_test_state(false);
        let ticketless = minted_extensions(&state, TenantTable::Terminal, Verb::Put, SESSION).await;
        assert!(
            extract::<TicketlessSession>(ticketless, &state)
                .await
                .is_ok(),
            "the terminal's context, with no ticket in it, is taken"
        );
        let ticketed = minted_extensions(&state, TenantTable::Workspace, Verb::Put, SESSION).await;
        assert_eq!(
            extract::<TicketlessSession>(ticketed, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "the workspace's context, with its ticket in it"
        );
    }

    const UPLOAD: &str = "/api/fs/upload";

    /// `POST /api/fs/upload` as both tenants mount it, each with several
    /// arms: the workspace's context holds a ticket and the terminal's holds
    /// none. The marker is declared here, for one test alone: over both
    /// rows, holding a ticket where the row's context has one, with a
    /// resolver that takes the way out of its row for the branch it is
    /// handed.
    struct PostUpload(());

    impl sealed::Bound for PostUpload {
        const ROWS: &'static [(TenantTable, RowKey)] = &[
            (
                TenantTable::Workspace,
                RowKey {
                    verb: Verb::Post,
                    path: UPLOAD,
                },
            ),
            (
                TenantTable::Terminal,
                RowKey {
                    verb: Verb::Post,
                    path: UPLOAD,
                },
            ),
        ];
        const SINGLE: Option<OpId> = None;
        type Ticket = Option<GateTicket>;
    }

    impl Endpoint for PostUpload {}

    impl resolver::Resolver for PostUpload {
        type Input = Branch;
        type Arms = Result<(), Box<Response>>;

        async fn resolve(row: Row<Self>, branch: Branch) -> Self::Arms {
            row.leave(branch)
        }
    }

    /// The answer to a request to `table`'s upload row whose resolver
    /// leaves the row through `branch`: 204 where the row let it out, and
    /// the row's refusal where it did not. The route is registered through
    /// a real assembly, so the request passes the row's own mint.
    async fn left_through(state: &Arc<AppState>, table: TenantTable, branch: Branch) -> Response {
        let mut assembly = Assembly::new(&state.workspace, table);
        let router = assembly.post(UPLOAD, move |row: Row<PostUpload>| async move {
            match row.resolve(branch).await {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(refused) => *refused,
            }
        });
        router
            .with_state(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(UPLOAD)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    /// A resolver leaves its row only through an arm the row's table states
    /// that runs no typed operation, and the branch is then recorded under
    /// the request's nonce. A branch the row has no arm for, and an arm
    /// that runs an operation, are answered 500 `unclassified branch` with
    /// no record.
    #[tokio::test]
    async fn a_row_is_left_only_through_an_arm_of_its_own_that_runs_no_operation() {
        let state = make_test_state(false);
        let log = state.workspace.gate.test_witness();
        let mut recorded = Vec::new();
        for (table, branch, leaves) in [
            // The arms of the terminal's row: its Files surface and the
            // filesystem.
            (TenantTable::Terminal, Branch::Standalone, true),
            (TenantTable::Terminal, Branch::Filesystem, true),
            // An arm of the terminal's read row, and none of this one.
            (TenantTable::Terminal, Branch::NoFiles, false),
            // The arms of the workspace's row that run no operation: the
            // refusal of another registered root, and the filesystem
            // outside every root.
            (TenantTable::Workspace, Branch::FsOtherRoot, true),
            (TenantTable::Workspace, Branch::FsOutside, true),
            // Its arms that run one.
            (TenantTable::Workspace, Branch::Workspace, false),
            (TenantTable::Workspace, Branch::FsInside, false),
            // An arm of the terminal's row, and none of the workspace's.
            (TenantTable::Workspace, Branch::Standalone, false),
        ] {
            let name = format!("{branch:?} on {table:?}");
            let response = left_through(&state, table, branch).await;
            let issued = issued(&response);
            assert_eq!(
                issued.ticket,
                table == TenantTable::Workspace,
                "{name}: only the workspace's row holds a ticket"
            );
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .expect("body");
            if leaves {
                assert_eq!(status, StatusCode::NO_CONTENT, "{name}");
                let record = BranchRecord {
                    table,
                    verb: Verb::Post,
                    path: UPLOAD,
                    branch,
                    nonce: issued.nonce,
                };
                assert_eq!(
                    log.branches_of(issued.nonce),
                    std::slice::from_ref(&record),
                    "{name}"
                );
                recorded.push(record);
            } else {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}");
                assert_eq!(
                    String::from_utf8_lossy(&body),
                    r#"{"error":"unclassified branch"}"#,
                    "{name}"
                );
                assert_eq!(log.branches_of(issued.nonce), [], "{name}");
            }
            assert_eq!(
                log.branches(),
                recorded,
                "{name}: a record of a branch no row let out, or one lost"
            );
        }
        assert_eq!(recorded.len(), 4);
        assert_eq!(log.admissions(), [], "no way out of a row admits a path");
    }

    const READ: &str = "/api/fs/{*path}";

    /// `GET /api/fs/{*path}` on a workspace tenant, whose arms are the read
    /// of a file, which is gated, the read of a draft, which holds a pin,
    /// and the filesystem's download. The marker is declared here, for one
    /// test alone: its row holds its ticket, and its resolver takes the way
    /// out of its row it is handed, for the branch it is handed.
    struct ReadRow(());

    impl sealed::Bound for ReadRow {
        const ROWS: &'static [(TenantTable, RowKey)] = &[(
            TenantTable::Workspace,
            RowKey {
                verb: Verb::Get,
                path: READ,
            },
        )];
        const SINGLE: Option<OpId> = None;
        type Ticket = GateTicket;
    }

    impl Endpoint for ReadRow {}

    /// A way out of a row.
    #[derive(Clone, Copy, Debug)]
    enum Exit {
        /// With nothing, as an arm that runs no operation is taken.
        Leave,
        /// With the admit of a file's read.
        ReadFile,
        /// With the admit of a draft's read.
        ReadDraft,
    }

    /// What a row let its resolver out with.
    enum Out {
        Left,
        File(Admit<ReadFile>),
        Draft(Admit<ReadDraft>),
    }

    /// What both reads run on, as a request that names nothing binds it.
    fn read_input() -> GetFsPathInput {
        GetFsPathInput {
            path: String::new(),
            query: ReadFileQuery::default(),
            headers: HeaderMap::new(),
        }
    }

    impl resolver::Resolver for ReadRow {
        type Input = (Exit, Branch);
        type Arms = Result<Out, Box<Response>>;

        async fn resolve(row: Row<Self>, (exit, branch): (Exit, Branch)) -> Self::Arms {
            match exit {
                Exit::Leave => row.leave(branch).map(|()| Out::Left),
                Exit::ReadFile => row
                    .admit_arm::<ReadFile>(branch, ReadFileInput::Http(read_input()))
                    .map(Out::File),
                Exit::ReadDraft => row
                    .admit_arm::<ReadDraft>(branch, read_input())
                    .map(Out::Draft),
            }
        }
    }

    /// What an admit says of where it was minted, as its own tenant's
    /// check of it hands that over: the admit's source and the generation
    /// it was minted in.
    #[derive(Clone)]
    struct Minted {
        source: Source,
        expected: u64,
    }

    /// The answer for an admit a row let out: 200 carrying what the admit
    /// says of its mint where `state`'s tenant takes it as its own for the
    /// operation, and the tenant's refusal where it does not.
    fn verified<O: TypedOp>(admit: Admit<O>, state: &AppState) -> Response {
        match admit.verify(&state.workspace) {
            Ok(admitted) => {
                let mut response = StatusCode::OK.into_response();
                response.extensions_mut().insert(Minted {
                    source: admitted.source,
                    expected: admitted.expected,
                });
                response
            }
            Err(refused) => refused.into_response(),
        }
    }

    /// The answer to a read of the workspace's file row whose resolver
    /// takes `exit` for `branch`: 204 where the row was left, 200 with the
    /// admit's mint where the row let an admit out, and the row's refusal
    /// where it let nothing out. The route is registered through a real
    /// assembly, so the request passes the row's own mint.
    async fn taken_through(state: &Arc<AppState>, exit: Exit, branch: Branch) -> Response {
        let mut assembly = Assembly::new(&state.workspace, TenantTable::Workspace);
        let router = assembly.get(
            READ,
            move |row: Row<ReadRow>, State(tenant): State<Arc<AppState>>| async move {
                match row.resolve((exit, branch)).await {
                    Ok(Out::Left) => StatusCode::NO_CONTENT.into_response(),
                    Ok(Out::File(admit)) => verified(admit, &tenant),
                    Ok(Out::Draft(admit)) => verified(admit, &tenant),
                    Err(refused) => *refused,
                }
            },
        );
        router
            .with_state(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .uri("/api/fs/note.md")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    /// A resolver comes out of its row with an admit only down an arm the
    /// row's table states that runs the operation the admit is for, gated
    /// or under a pin. The admit names the row, the branch and the
    /// request's nonce, in the generation of the row's ticket, its tenant
    /// takes it as its own for that operation, and the branch is recorded
    /// under the nonce. An arm that runs another operation, an arm that
    /// runs none and a branch the row has no arm for are answered 500
    /// `unclassified branch` with no record, as is leaving the row through
    /// an arm that runs an operation.
    #[tokio::test]
    async fn a_row_admits_only_down_an_arm_that_runs_the_operation_asked() {
        let state = make_test_state(false);
        let log = state.workspace.gate.test_witness();
        let generation = state.workspace.gate.test_generation();
        let mut recorded = Vec::new();
        for (exit, branch, out) in [
            // Each read down its own arm.
            (Exit::ReadFile, Branch::Workspace, true),
            (Exit::ReadDraft, Branch::Draft, true),
            // Each read down the other's arm, which runs an operation, and
            // not the one asked.
            (Exit::ReadDraft, Branch::Workspace, false),
            (Exit::ReadFile, Branch::Draft, false),
            // The download's arm runs no operation: no admit comes out of
            // it, and the row is left through it.
            (Exit::ReadFile, Branch::Filesystem, false),
            (Exit::ReadDraft, Branch::Filesystem, false),
            (Exit::Leave, Branch::Filesystem, true),
            // The arms that run an operation are not left.
            (Exit::Leave, Branch::Workspace, false),
            (Exit::Leave, Branch::Draft, false),
            // An arm of the upload row, and none of this one.
            (Exit::ReadFile, Branch::FsInside, false),
        ] {
            let name = format!("{exit:?} for {branch:?}");
            let response = taken_through(&state, exit, branch).await;
            let issued = issued(&response);
            assert!(issued.ticket, "{name}: the row holds a ticket");
            let status = response.status();
            let minted = response.extensions().get::<Minted>().cloned();
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .expect("body");
            if out {
                match exit {
                    Exit::Leave => {
                        assert_eq!(status, StatusCode::NO_CONTENT, "{name}");
                        assert!(
                            minted.is_none(),
                            "{name}: a row that was left let an admit out"
                        );
                    }
                    Exit::ReadFile | Exit::ReadDraft => {
                        assert_eq!(status, StatusCode::OK, "{name}");
                        let Some(Minted { source, expected }) = minted else {
                            panic!("{name}: the row let no admit out");
                        };
                        let named = match source {
                            Source::Http {
                                table,
                                row,
                                branch,
                                nonce,
                            } => (table, row, branch, nonce, expected),
                            Source::Mcp { .. } => panic!("{name}: a row let a hosted admit out"),
                            Source::Control { .. } => {
                                panic!("{name}: a row let a control admit out")
                            }
                        };
                        assert_eq!(
                            named,
                            (
                                TenantTable::Workspace,
                                RowKey {
                                    verb: Verb::Get,
                                    path: READ,
                                },
                                Some(branch),
                                issued.nonce,
                                generation,
                            ),
                            "{name}: (the table, the row, the branch, the nonce, the generation) \
                             the admit names"
                        );
                    }
                }
                let record = BranchRecord {
                    table: TenantTable::Workspace,
                    verb: Verb::Get,
                    path: READ,
                    branch,
                    nonce: issued.nonce,
                };
                assert_eq!(
                    log.branches_of(issued.nonce),
                    std::slice::from_ref(&record),
                    "{name}"
                );
                recorded.push(record);
            } else {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}");
                assert_eq!(
                    String::from_utf8_lossy(&body),
                    r#"{"error":"unclassified branch"}"#,
                    "{name}"
                );
                assert_eq!(log.branches_of(issued.nonce), [], "{name}");
            }
            assert_eq!(
                log.branches(),
                recorded,
                "{name}: a record of a branch no row let out, or one lost"
            );
        }
        assert_eq!(recorded.len(), 3);
        assert_eq!(log.admissions(), [], "no way out of a row admits a path");
    }

    /// Every row of `/api/session` on both tenants, declared here, for one
    /// test alone, as one endpoint whose resolver takes its row by tenant
    /// for the delete of a session blob: only the two `DELETE` rows are
    /// that operation's as two tenants mount it.
    struct AnySession(());

    impl sealed::Bound for AnySession {
        const ROWS: &'static [(TenantTable, RowKey)] = &[
            (
                TenantTable::Workspace,
                RowKey {
                    verb: Verb::Get,
                    path: SESSION,
                },
            ),
            (
                TenantTable::Workspace,
                RowKey {
                    verb: Verb::Put,
                    path: SESSION,
                },
            ),
            (
                TenantTable::Workspace,
                RowKey {
                    verb: Verb::Delete,
                    path: SESSION,
                },
            ),
            (
                TenantTable::Terminal,
                RowKey {
                    verb: Verb::Get,
                    path: SESSION,
                },
            ),
            (
                TenantTable::Terminal,
                RowKey {
                    verb: Verb::Put,
                    path: SESSION,
                },
            ),
            (
                TenantTable::Terminal,
                RowKey {
                    verb: Verb::Delete,
                    path: SESSION,
                },
            ),
        ];
        const SINGLE: Option<OpId> = None;
        type Ticket = Option<GateTicket>;
    }

    impl Endpoint for AnySession {}

    impl resolver::Resolver for AnySession {
        type Input = SessionQuery;
        type Arms = ByTenant<SessionDelete>;

        async fn resolve(row: Row<Self>, input: SessionQuery) -> Self::Arms {
            row.by_tenant(input)
        }
    }

    /// The answer to a request to `table`'s session row of `verb` whose
    /// resolver takes the row by tenant for the delete of a session blob:
    /// the name of the arm the row gave, or the row's refusal. The route is
    /// registered through a real assembly, so the request passes the row's
    /// own mint.
    async fn taken_by_tenant(state: &Arc<AppState>, table: TenantTable, verb: Verb) -> Response {
        let handler = |row: Row<AnySession>| async move {
            let uri: axum::http::Uri = "/api/session?w=w-1".parse().expect("a request target");
            let axum::extract::Query(query) =
                axum::extract::Query::<SessionQuery>::try_from_uri(&uri).expect("a session query");
            match row.resolve(query).await {
                ByTenant::Workspace(_admit) => "workspace".into_response(),
                ByTenant::Terminal(_input) => "terminal".into_response(),
                ByTenant::Refused(refused) => refused,
            }
        };
        let mut assembly = Assembly::new(&state.workspace, table);
        let (method, router) = match verb {
            Verb::Get => ("GET", assembly.get(SESSION, handler)),
            Verb::Put => ("PUT", assembly.put(SESSION, handler)),
            Verb::Delete => ("DELETE", assembly.delete(SESSION, handler)),
            other => panic!("no session route for {other:?}"),
        };
        router
            .with_state(Arc::clone(state))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(SESSION)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible router")
    }

    /// A row taken by tenant gives the operation's admit where its effect
    /// is that operation, and the input back where it has no workspace
    /// effect. A row of another operation, and a row of any other effect,
    /// are answered 500 `unclassified branch`. No branch is recorded and no
    /// path is admitted either way: the rows of two tenants are not arms of
    /// one row.
    #[tokio::test]
    async fn a_row_is_taken_by_tenant_only_as_its_operations_row_or_one_with_no_workspace_effect() {
        let state = make_test_state(false);
        let log = state.workspace.gate.test_witness();
        for (table, verb, arm) in [
            // The delete's own row on each tenant.
            (TenantTable::Workspace, Verb::Delete, Some("workspace")),
            (TenantTable::Terminal, Verb::Delete, Some("terminal")),
            // Another row with no workspace effect: this way out cannot
            // tell it from the delete's, and the marker's rows must.
            (TenantTable::Terminal, Verb::Put, Some("terminal")),
            // A row of another operation.
            (TenantTable::Workspace, Verb::Put, None),
            // Rows that read.
            (TenantTable::Workspace, Verb::Get, None),
            (TenantTable::Terminal, Verb::Get, None),
        ] {
            let name = format!("{verb:?} on {table:?}");
            let response = taken_by_tenant(&state, table, verb).await;
            let issued = issued(&response);
            assert_eq!(
                issued.ticket,
                table == TenantTable::Workspace && verb != Verb::Get,
                "{name}: only a row that runs an operation holds a ticket"
            );
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .expect("body");
            let body = String::from_utf8_lossy(&body);
            match arm {
                Some(arm) => {
                    assert_eq!(status, StatusCode::OK, "{name}");
                    assert_eq!(body, arm, "{name}");
                }
                None => {
                    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}");
                    assert_eq!(body, r#"{"error":"unclassified branch"}"#, "{name}");
                }
            }
            assert_eq!(log.branches(), [], "{name}: no branch is taken");
        }
        assert_eq!(log.admissions(), [], "no way out of a row admits a path");
    }
}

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
//! holds of its context's ticket, and a row of one operation holds the
//! ticket itself: consuming the row ([`Row::admit`]) is the one way to an
//! admit of an HTTP request.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;

use super::super::op::{
    Admit, CreatePath, DeletePath, HttpOp, MovePaths, RequestRebuild, ResolveConflict,
    TransferPaths, TypedOp,
};
use super::super::{GateTicket, PathGate};
use crate::route_authority::{Branch, OpId, RouteEffect, TenantTable, Verb};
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
    pub(super) fn draw() -> Self {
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
        /// ticket itself where every one of those rows holds one.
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

/// The context of the request, taken from its slot: what a handler of the
/// endpoint `E` extracts first and consumes to act on its row. It keeps the
/// context's ticket as `E`'s rows hold it.
///
/// Extraction answers 500 `unticketed` unless the request passed the mint of
/// one of `E`'s rows on this tenant and its context is still there to take.
pub(crate) struct Row<E: Endpoint> {
    table: TenantTable,
    nonce: Nonce,
    ticket: E::Ticket,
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
        // Whatever the endpoint holds, a row whose effect may run a typed
        // operation has its ticket.
        if effect.ticketed() && ticket.is_none() {
            return Err(unticketed("the row's context holds no ticket"));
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
            nonce,
            ticket,
        })
    }
}

/// The answer to a handler whose request holds no context it may take.
fn unticketed(why: &'static str) -> Response {
    tracing::error!(why, "row extraction refused");
    crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, "unticketed".into())
}

/// A row, consumed: what [`Row::admit`] hands over for the admit, with
/// what the row's ticket held, which is consumed for it. Only this module
/// builds one, its last field being private to it, and only from a row it
/// extracted, so an admit of an HTTP request is always made from the ticket
/// that request's mint issued.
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

#[cfg(test)]
impl<E: SingleOp> Row<E> {
    /// The row of `E` as a request to `state`'s tenant holds it once the
    /// row's mint has issued its context and the extractor has taken it: the
    /// endpoint's one row, a fresh nonce, and a ticket of the tenant's own
    /// gate in the generation the gate is in now. It serves the tests that
    /// call a handler as a plain function, where no router mints for them.
    pub(crate) fn test_minted(state: &Arc<AppState>) -> Self {
        let &[(table, row)] = E::ROWS else {
            panic!("a test mint serves an endpoint of one row");
        };
        let gate = &state.workspace.gate;
        let (generation, _open) = gate.sampled();
        Self {
            table,
            nonce: Nonce::draw(),
            ticket: GateTicket::mint(Arc::downgrade(gate), generation, row),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::Extensions;
    use tower::ServiceExt;

    use super::super::Assembly;
    use super::*;
    use crate::route_authority::{self, RouteRow};
    use crate::state::test_support::make_test_state;

    /// What one endpoint marker claims: its rows, and the one operation
    /// they run.
    struct Claim {
        name: &'static str,
        rows: &'static [(TenantTable, RowKey)],
        single: Option<OpId>,
    }

    fn claim<E: Endpoint>(name: &'static str) -> Claim {
        Claim {
            name,
            rows: E::ROWS,
            single: E::SINGLE,
        }
    }

    /// Every endpoint marker this module declares. A new marker is added
    /// here.
    fn declared() -> Vec<Claim> {
        vec![
            claim::<PostIndexRebuild>("PostIndexRebuild"),
            claim::<DeleteFsPath>("DeleteFsPath"),
            claim::<PostFs>("PostFs"),
            claim::<PostMove>("PostMove"),
            claim::<PostFsTransfer>("PostFsTransfer"),
            claim::<PostSessionConflictsResolve>("PostSessionConflictsResolve"),
        ]
    }

    fn table_row(table: TenantTable, key: RowKey) -> Option<&'static RouteRow> {
        route_authority::row(table.rows(), key.verb, key.path)
    }

    /// Each declared marker claims rows its table holds, whose effect is the
    /// one gated operation the marker names, and no row is claimed by two
    /// markers.
    #[test]
    fn every_declared_endpoint_claims_rows_of_its_operation() {
        let declared = declared();
        assert!(!declared.is_empty());
        let mut claimed = Vec::new();
        for Claim { name, rows, single } in declared {
            assert!(!rows.is_empty(), "{name} claims no row");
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
            }
        }
    }

    const REBUILD: &str = "/api/index/rebuild";
    const SESSION: &str = "/api/session";

    /// `PUT /api/session` as both tenants mount it: the workspace's row runs
    /// a typed operation and holds a ticket, and the terminal's holds none.
    /// No handler extracts this row, so the marker is declared here, for
    /// these tests alone: over both rows, holding a ticket where the row's
    /// context has one.
    struct PutSession(());

    impl sealed::Bound for PutSession {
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
        type Ticket = Option<GateTicket>;
    }

    impl Endpoint for PutSession {}

    /// A ticket or none, as the row's context has it.
    impl sealed::Hold for Option<GateTicket> {
        fn of(ticket: Option<GateTicket>) -> Option<Self> {
            Some(ticket)
        }
    }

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
}

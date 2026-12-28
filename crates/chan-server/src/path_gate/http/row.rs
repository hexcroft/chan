//! What a request carries from its route's mint to its handler, and the
//! extractor that takes it.
//!
//! The mint puts a [`RowContext`] in the request's extensions behind a
//! [`TicketSlot`]. Extensions must be `Clone`, and a ticket must not be: the
//! slot's clones share one cell, and the first [`Row`] extracted from any of
//! them takes the context out, so a request yields its context once.
//!
//! A handler names the row it serves by the endpoint marker of its
//! [`Row<E>`]: extraction refuses a context minted for any other row, so the
//! handler's signature, not the request, picks the operation its admit is
//! for.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;

use super::super::op::{Admit, HttpOp, RequestRebuild, TypedOp};
use super::super::{Binding, GateTicket};
use crate::route_authority::{OpId, RouteEffect, TenantTable, Verb};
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
/// row's effect, the request's nonce, and a ticket where the effect may run
/// a typed operation.
pub(super) struct RowContext {
    pub(super) table: TenantTable,
    pub(super) row: RowKey,
    pub(super) effect: RouteEffect,
    pub(super) nonce: Nonce,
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
    use super::{OpId, RowKey, TenantTable};

    /// What ties an endpoint marker to the rows it may extract.
    pub trait Bound {
        /// The rows: one, or one for each tenant that mounts the handler.
        const ROWS: &'static [(TenantTable, RowKey)];
        /// The operation every one of those rows runs, for a marker whose
        /// rows are gated rows of one operation.
        const SINGLE: Option<OpId>;
    }
}

/// The marker of one route a handler serves, named by the handler's
/// [`Row<E>`]. Implemented only here and never constructed.
pub(crate) trait Endpoint: sealed::Bound + Sized + 'static {}

/// An endpoint whose rows run one typed operation: its row is consumed by
/// [`Row::admit`].
pub(crate) trait SingleOp: Endpoint {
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
}

impl Endpoint for PostIndexRebuild {}

impl SingleOp for PostIndexRebuild {
    type Op = RequestRebuild;
}

/// The context of the request, taken from its slot: what a handler of the
/// endpoint `E` extracts first and consumes to act on its row.
///
/// Extraction answers 500 `unticketed` unless the request passed the mint of
/// one of `E`'s rows on this tenant and its context is still there to take.
pub(crate) struct Row<E: Endpoint> {
    context: RowContext,
    endpoint: PhantomData<fn() -> E>,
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
        if !E::ROWS.contains(&(context.table, context.row)) {
            return Err(unticketed("the context is another row's"));
        }
        if let Some(ticket) = &context.ticket {
            let own_gate = std::ptr::eq(
                ticket.binding.gate.as_ptr(),
                Arc::as_ptr(&state.workspace.gate),
            );
            if !own_gate || ticket.row != context.row {
                return Err(unticketed(
                    "the ticket is another tenant's or another row's",
                ));
            }
        }
        if let Some(op) = E::SINGLE {
            if context.effect != RouteEffect::Gated(op) || context.ticket.is_none() {
                return Err(unticketed("the row does not run the endpoint's operation"));
            }
        }
        Ok(Self {
            context,
            endpoint: PhantomData,
        })
    }
}

/// The answer to a handler whose request holds no context it may take.
fn unticketed(why: &'static str) -> Response {
    tracing::error!(why, "row extraction refused");
    crate::error::err(StatusCode::INTERNAL_SERVER_ERROR, "unticketed".into())
}

impl<E: SingleOp> Row<E> {
    /// The admit of the row's operation on `input`, what of the request the
    /// operation runs on. The row is consumed: a request admits once.
    pub(crate) fn admit(self, input: <E::Op as TypedOp>::Input) -> Admit<E::Op> {
        let RowContext {
            table,
            row,
            nonce,
            ticket,
            ..
        } = self.context;
        // Extraction took a ticket for every row of one operation. A row
        // without one yields an admit no gate owns, which every operation
        // refuses.
        let binding = match ticket {
            Some(ticket) => ticket.binding,
            None => Binding::unbound(),
        };
        Admit::from_row(table, row, None, nonce, binding, input)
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
        vec![claim::<PostIndexRebuild>("PostIndexRebuild")]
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

    /// The extensions of a request to `path`, as the row's own mint leaves
    /// them for the handler.
    async fn minted_extensions(
        state: &Arc<AppState>,
        table: TenantTable,
        path: &'static str,
    ) -> Extensions {
        let (seen, minted) = tokio::sync::oneshot::channel();
        let seen = Arc::new(Mutex::new(Some(seen)));
        let mut assembly = Assembly::new(&state.workspace, table);
        let router = assembly
            .post(path, move |request: Request| {
                let seen = Arc::clone(&seen);
                async move {
                    let seen = seen.lock().unwrap().take().expect("one request");
                    let _ = seen.send(request.extensions().clone());
                }
            })
            .with_state(Arc::clone(state));
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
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
        let original = minted_extensions(&state, TenantTable::Workspace, REBUILD).await;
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
        let original = minted_extensions(&state, TenantTable::Workspace, REBUILD).await;
        let clone = original.clone();
        assert!(extract::<PostIndexRebuild>(clone, &state).await.is_ok());
        assert_eq!(
            extract::<PostIndexRebuild>(original, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR)
        );
    }

    /// Extraction refuses a request with no slot, a context minted for
    /// another row, and a ticket of another tenant's gate.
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
        let other_row =
            minted_extensions(&state, TenantTable::Workspace, "/api/storage/reset").await;
        assert_eq!(
            extract::<PostIndexRebuild>(other_row, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "another row's context"
        );
        let other_tenant = make_test_state(false);
        let foreign = minted_extensions(&other_tenant, TenantTable::Workspace, REBUILD).await;
        assert_eq!(
            extract::<PostIndexRebuild>(foreign, &state).await.err(),
            Some(StatusCode::INTERNAL_SERVER_ERROR),
            "another tenant's ticket"
        );
        let own = minted_extensions(&state, TenantTable::Workspace, REBUILD).await;
        assert!(extract::<PostIndexRebuild>(own, &state).await.is_ok());
    }
}

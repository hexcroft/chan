//! The HTTP side of the path gate: how a tenant's router is assembled over
//! its route table, and what each registered route is given per request.
//!
//! A tenant's routes are registered through an [`Assembly`], one method and
//! one path at a time. The assembly looks the registration up in the
//! tenant's table and wraps that one method in the mint, a layer bound to
//! the row it found, so what a request is issued never depends on what a
//! handler says about itself. A registration with no row is mounted as a
//! refusal. The mint is the innermost layer of its route: a request the
//! tenant's bearer check or a lane's guard refused never reaches it, and
//! holds nothing.
//!
//! What the mint issues is a context of the row ([`row`]), with a ticket
//! where the row may run a typed operation. Issuing and extracting touch no
//! gate state: a request an extractor rejects after the mint drops its
//! context unused, and only an operation's own checks and admissions decide
//! what runs.

mod admin;
pub(crate) mod attachments;
mod contacts;
pub(crate) mod drafts;
pub(crate) mod files;
pub(crate) mod open;
mod row;
pub(crate) mod sessions;
pub(crate) mod team_config;
pub(crate) mod terminal_files;
#[cfg(test)]
pub(in crate::path_gate) mod test_support;

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{self, MethodRouter};
use axum::Router;

pub(in crate::path_gate) use self::row::Spent;
pub(crate) use self::row::{Nonce, Row, RowKey};
use self::row::{RowContext, TicketSlot};
use super::{PathGate, TenantWorkspace};
use crate::route_authority::{
    self, unclassified_route, ExternalKind, OpId, RouteEffect, RouteRow, TenantTable, Verb,
    EVERY_VERB, FALLBACK,
};
use crate::state::AppState;

/// The endpoint markers a handler names in its [`Row`].
pub(crate) mod endpoint {
    pub(crate) use super::row::{
        DeleteFsPath, DeleteScreensaverPin, DeleteSession, GetDocWs, GetFsPath, GetSceneWs,
        GetTerminalFsPath, PatchScreensaverState, PostAttachments, PostContactsImport,
        PostDiagramsNew, PostDocSync, PostDraftsDiscard, PostDraftsNew, PostDraftsPromote, PostFs,
        PostFsTransfer, PostFsUpload, PostIndexRebuild, PostMetadataImport, PostMove, PostOpen,
        PostPreflightDecision, PostReportsDisable, PostReportsEnable, PostScreensaverPin,
        PostSessionConflictsResolve, PostStorageReset, PostTeamConfigWrite, PostTerminalFsUpload,
        PutExcludedDirs, PutFsPath, PutSession,
    };
    #[cfg(feature = "embeddings")]
    pub(crate) use super::row::{
        PatchSemanticModel, PostSemanticDisable, PostSemanticDownload, PostSemanticEnable,
    };
}

/// The routes of one tenant's router as they are registered: the table they
/// are looked up in, the tenant's gate, which every ticket the routes issue
/// is bound to, and every `(verb, path)` registered so far.
///
/// Each registration method answers a router of that one route, which the
/// tenant's builder merges into its lanes; routes of one path merge into one
/// method router. A builder names a path and a handler and never a row, an
/// effect or a layer of the mint's.
pub(in crate::path_gate) struct Assembly {
    table: TenantTable,
    gate: Weak<PathGate>,
    produced: BTreeSet<(Verb, &'static str)>,
}

impl Assembly {
    /// An assembly of `tenant`'s routes over `table`, with nothing
    /// registered.
    pub(in crate::path_gate) fn new(tenant: &TenantWorkspace, table: TenantTable) -> Self {
        Self {
            table,
            gate: Arc::downgrade(&tenant.gate),
            produced: BTreeSet::new(),
        }
    }

    /// `handler` on GET `path`. HEAD is answered by the same route.
    pub(in crate::path_gate) fn get<H, T>(
        &mut self,
        path: &'static str,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        self.register(
            Verb::Get,
            path,
            routing::get(handler),
            routing::get(unclassified_route),
        )
    }

    /// `handler` on POST `path`.
    pub(in crate::path_gate) fn post<H, T>(
        &mut self,
        path: &'static str,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        self.register(
            Verb::Post,
            path,
            routing::post(handler),
            routing::post(unclassified_route),
        )
    }

    /// `handler` on PUT `path`.
    pub(in crate::path_gate) fn put<H, T>(
        &mut self,
        path: &'static str,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        self.register(
            Verb::Put,
            path,
            routing::put(handler),
            routing::put(unclassified_route),
        )
    }

    /// `handler` on PATCH `path`.
    pub(in crate::path_gate) fn patch<H, T>(
        &mut self,
        path: &'static str,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        self.register(
            Verb::Patch,
            path,
            routing::patch(handler),
            routing::patch(unclassified_route),
        )
    }

    /// `handler` on DELETE `path`.
    pub(in crate::path_gate) fn delete<H, T>(
        &mut self,
        path: &'static str,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        self.register(
            Verb::Delete,
            path,
            routing::delete(handler),
            routing::delete(unclassified_route),
        )
    }

    /// One method on one path: `method_router`, which names that method
    /// alone, under the mint bound to the row the table holds for it. With
    /// no row the route answers `unclassified` instead.
    ///
    /// `route_layer` wraps the method's endpoint and leaves the method
    /// router's fallback alone, so the mint never runs for a method the
    /// path does not serve.
    fn register(
        &mut self,
        verb: Verb,
        path: &'static str,
        method_router: MethodRouter<Arc<AppState>>,
        unclassified: MethodRouter<Arc<AppState>>,
    ) -> Router<Arc<AppState>> {
        self.produced.insert((verb, path));
        let endpoint = match route_authority::row(self.table.rows(), verb, path) {
            Some(row) => {
                let bound = Mint {
                    table: self.table,
                    row,
                    gate: Weak::clone(&self.gate),
                };
                method_router.route_layer(middleware::from_fn_with_state(bound, mint))
            }
            None => {
                tracing::error!(?verb, path, "route registered with no row in its table");
                unclassified
            }
        };
        Router::new().route(path, endpoint)
    }

    /// `handler` on every method of `path`, with no mint: a proxy to an
    /// extension's own process, which holds no ticket. Each of the eight
    /// verbs must have a row that says so, or the path answers the
    /// unclassified refusal.
    pub(in crate::path_gate) fn any_external<H, T>(
        &mut self,
        path: &'static str,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        let rows = self.table.rows();
        let classified = EVERY_VERB.iter().all(|verb| {
            matches!(
                route_authority::row(rows, *verb, path),
                Some((.., RouteEffect::External(ExternalKind::Extension)))
            )
        });
        for verb in EVERY_VERB {
            self.produced.insert((verb, path));
        }
        let endpoint = if classified {
            routing::any(handler)
        } else {
            tracing::error!(
                path,
                "every-method route registered without its eight extension rows"
            );
            routing::any(unclassified_route)
        };
        Router::new().route(path, endpoint)
    }

    /// `handler` as the router's fallback, with no mint: the embedded shell
    /// and its assets. The table's fallback row must say so, or the fallback
    /// answers the unclassified refusal.
    pub(in crate::path_gate) fn fallback_static<H, T>(
        &mut self,
        handler: H,
    ) -> Router<Arc<AppState>>
    where
        H: Handler<T, Arc<AppState>>,
        T: 'static,
    {
        self.produced.insert((Verb::Any, FALLBACK));
        route_authority::checked_fallback(
            self.table.rows(),
            RouteEffect::Static,
            Router::new().fallback(handler),
        )
    }

    /// The rows of the table nothing was registered for, in the table's
    /// order.
    pub(in crate::path_gate) fn finish(self) -> Vec<(Verb, &'static str)> {
        self.table
            .rows()
            .iter()
            .map(|(verb, path, ..)| (*verb, *path))
            .filter(|key| !self.produced.contains(key))
            .collect()
    }

    /// Every `(verb, path)` registered so far, with or without a row.
    #[cfg(test)]
    pub(in crate::path_gate) fn produced(&self) -> BTreeSet<(Verb, &'static str)> {
        self.produced.clone()
    }
}

/// What the mint of one registered method is bound to: the row the assembly
/// found for it in its table, and the tenant's gate.
#[derive(Clone)]
struct Mint {
    table: TenantTable,
    row: &'static RouteRow,
    gate: Weak<PathGate>,
}

/// The gate a ticket was minted at and the generation the gate was in then.
/// The gate is held weakly: a ticket keeps no tenant alive.
struct Binding {
    gate: Weak<PathGate>,
    generation: u64,
}

/// What a route's mint issues a request whose row may run a typed
/// operation: the gate and generation the request was minted in, and the
/// row it was minted for. It is the one thing an HTTP admit is made from:
/// the admit takes its gate, its generation and its row from the ticket its
/// request's row was holding, which is consumed for it. It cannot be cloned
/// or copied, and outside tests only the mint builds one: its fields are
/// private to this module and its children, so no other part of the path
/// gate can build or open one.
pub(crate) struct GateTicket {
    binding: Binding,
    row: RowKey,
}

impl GateTicket {
    /// The ticket of a request to `row`, minted at `gate` in `generation`.
    /// It is declared beside the mint, its one caller outside tests, and is
    /// private to this module.
    fn mint(gate: Weak<PathGate>, generation: u64, row: RowKey) -> Self {
        Self {
            binding: Binding { gate, generation },
            row,
        }
    }
}

/// What the WebSocket upgrade answers a method other than GET, in its own
/// words: the mint refuses a HEAD of a socket route as the upgrade would.
const METHOD_NOT_GET: &str = "Request method must be `GET`";

/// The mint: the innermost layer of one registered method. It puts the
/// row's context in the request for the handler's [`Row`] to take: the
/// table and row it is bound to, a fresh nonce, the tenant's gate, and,
/// where the row's effect may run a typed operation, a ticket of the gate's
/// generation as it is now.
///
/// A router with no HEAD endpoint serves HEAD from its GET endpoint, through
/// this layer. The two socket rows, a document's and a drawing's upgrade,
/// have nothing to answer a HEAD with, so the mint refuses it with the
/// upgrade's own 405 and issues nothing.
async fn mint(State(mint): State<Mint>, mut request: Request, next: Next) -> Response {
    let (verb, path, _, effect) = *mint.row;
    let socket = verb == Verb::Get
        && matches!(
            effect,
            RouteEffect::Gated(OpId::DocSocket | OpId::SceneSocket)
        );
    if socket && request.method() == Method::HEAD {
        let response = (StatusCode::METHOD_NOT_ALLOWED, METHOD_NOT_GET).into_response();
        #[cfg(test)]
        let response = witnessed(response, mint.row, None);
        return response;
    }
    let row = RowKey { verb, path };
    let nonce = Nonce::draw();
    // A gate that is gone has no generation to mint in: the context then
    // carries no ticket, and a handler that needs one is refused.
    let ticket = if effect.ticketed() {
        mint.gate.upgrade().map(|gate| {
            let (generation, _open) = gate.sampled();
            GateTicket::mint(Weak::clone(&mint.gate), generation, row)
        })
    } else {
        None
    };
    #[cfg(test)]
    let issued = Issued {
        nonce,
        ticket: ticket.is_some(),
    };
    request
        .extensions_mut()
        .insert(TicketSlot::holding(RowContext {
            table: mint.table,
            row,
            effect,
            nonce,
            gate: Weak::clone(&mint.gate),
            ticket,
        }));
    let response = next.run(request).await;
    #[cfg(test)]
    let response = witnessed(response, mint.row, Some(issued));
    response
}

/// What a response carries, in tests, from the mint its request passed
/// through: the row the mint is bound to and what it issued. A response
/// with none never reached a mint.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MintWitness {
    pub(crate) verb: Verb,
    pub(crate) path: &'static str,
    /// The slot the mint issued; none where it answered the request itself.
    pub(crate) issued: Option<Issued>,
}

/// One issued slot, as a test reads it: the request's nonce, which names
/// the request in the gate's records, and whether the slot holds a ticket.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Issued {
    pub(crate) nonce: Nonce,
    pub(crate) ticket: bool,
}

#[cfg(test)]
fn witnessed(mut response: Response, row: &'static RouteRow, issued: Option<Issued>) -> Response {
    response.extensions_mut().insert(MintWitness {
        verb: row.0,
        path: row.1,
        issued,
    });
    response
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::state::test_support::make_test_state;

    async fn ok() {}

    async fn answer(
        router: Router<Arc<AppState>>,
        method: &str,
        uri: &str,
    ) -> (StatusCode, String) {
        let response = router
            .with_state(make_test_state(false))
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

    /// A method registered for a row of the table is served by its handler;
    /// one registered for no row answers the unclassified refusal, on that
    /// method alone.
    #[tokio::test]
    async fn a_registration_with_no_row_serves_the_unclassified_answer() {
        let mut assembly = Assembly::new(&make_test_state(false).workspace, TenantTable::Terminal);
        let router = Router::new()
            .merge(assembly.get("/api/build-info", ok))
            .merge(assembly.get("/api/unlisted", ok))
            // The path has rows, and none for this verb.
            .merge(assembly.patch("/api/session", ok));
        assert_eq!(
            answer(router.clone(), "GET", "/api/build-info").await.0,
            StatusCode::OK
        );
        assert_eq!(
            answer(router.clone(), "GET", "/api/unlisted").await,
            (StatusCode::INTERNAL_SERVER_ERROR, UNCLASSIFIED.to_string())
        );
        assert_eq!(
            answer(router.clone(), "PATCH", "/api/session").await,
            (StatusCode::INTERNAL_SERVER_ERROR, UNCLASSIFIED.to_string())
        );
        assert_eq!(
            answer(router, "POST", "/api/unlisted").await.0,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    /// An every-method registration is served only where each of the eight
    /// verbs has an extension row: the terminal table has none.
    #[tokio::test]
    async fn an_every_method_registration_needs_its_eight_extension_rows() {
        const PROXY: &str = "/_chan/extensions/{id}/{capability}/";
        let mut workspace =
            Assembly::new(&make_test_state(false).workspace, TenantTable::Workspace);
        let served = workspace.any_external(PROXY, ok);
        assert_eq!(
            answer(served, "TRACE", "/_chan/extensions/a/b/").await.0,
            StatusCode::OK
        );
        let mut terminal = Assembly::new(&make_test_state(false).workspace, TenantTable::Terminal);
        let refused = terminal.any_external(PROXY, ok);
        assert_eq!(
            answer(refused, "TRACE", "/_chan/extensions/a/b/").await,
            (StatusCode::INTERNAL_SERVER_ERROR, UNCLASSIFIED.to_string())
        );
        // A path with rows of another effect is refused as well.
        let mut terminal = Assembly::new(&make_test_state(false).workspace, TenantTable::Terminal);
        let refused = terminal.any_external("/api/session", ok);
        assert_eq!(
            answer(refused, "GET", "/api/session").await,
            (StatusCode::INTERNAL_SERVER_ERROR, UNCLASSIFIED.to_string())
        );
    }

    /// `finish` names every row of the table nothing was registered for, and
    /// no row that was.
    #[test]
    fn finish_reports_the_rows_never_produced() {
        let table = TenantTable::Terminal.rows();
        let untouched = Assembly::new(&make_test_state(false).workspace, TenantTable::Terminal);
        assert_eq!(untouched.finish().len(), table.len());

        let mut assembly = Assembly::new(&make_test_state(false).workspace, TenantTable::Terminal);
        let _ = assembly.get("/api/build-info", ok);
        let _ = assembly.fallback_static(ok);
        let _ = assembly.get("/api/unlisted", ok);
        assert!(assembly.produced().contains(&(Verb::Get, "/api/unlisted")));
        let missing = assembly.finish();
        assert_eq!(missing.len(), table.len() - 2);
        assert!(!missing.contains(&(Verb::Get, "/api/build-info")));
        assert!(!missing.contains(&(Verb::Any, FALLBACK)));
        assert!(missing.contains(&(Verb::Get, "/api/health")));
    }
}

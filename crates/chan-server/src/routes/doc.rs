//! The document session routes: `GET /api/doc/ws`, the socket of one
//! document attachment, and `POST /api/doc/sync`, one exchange of that
//! socket over HTTP.
//!
//! Each handler takes its row's context and what the request carries, binds
//! the latter to the row's admit and hands the admit to the tenant's
//! operation. The sessions themselves, their loops and the frames of the
//! wire contract live in `crate::path_gate::session::doc`; this module
//! re-exports the items other modules name here.

use std::sync::Arc;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::State;
use axum::response::Response;

use crate::extract::{Json, Query};
use crate::path_gate::{endpoint, Row, SyncBody};
use crate::state::AppState;

pub(crate) use crate::path_gate::session::doc::{
    names_another_root, PeerCursor, ServerFrame, WireUpdate,
};
#[cfg(test)]
pub(crate) use crate::path_gate::session::doc::{schedule_ws, tests, CAPS};
pub(crate) use crate::path_gate::DocQuery;

/// `GET /api/doc/ws`: the dial's query and the upgrade of its connection,
/// bound to the row's admit, for
/// [`crate::path_gate::TenantWorkspace::op_doc_socket`].
pub async fn api_doc_ws(
    row: Row<endpoint::GetDocWs>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<DocQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    state
        .workspace
        .op_doc_socket(&state, row.admit((query, ws)))
}

/// `POST /api/doc/sync`: the request's body, bound to the row's admit, for
/// [`crate::path_gate::TenantWorkspace::op_doc_sync`].
pub async fn api_doc_sync(
    row: Row<endpoint::PostDocSync>,
    State(state): State<Arc<AppState>>,
    Json(body): Json<SyncBody>,
) -> Response {
    state.workspace.op_doc_sync(&state, row.admit(body)).await
}

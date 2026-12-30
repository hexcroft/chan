//! The drawing session route: `GET /api/scene/ws`, the socket of one
//! drawing attachment.
//!
//! The handler takes its row's context and what the dial carries, binds the
//! latter to the row's admit and hands the admit to the tenant's operation.
//! The sessions themselves, their loop and the frames of the wire contract
//! live in `crate::path_gate::session::scene`.

use std::sync::Arc;

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::State;
use axum::response::Response;

use crate::extract::Query;
use crate::path_gate::{endpoint, Row, SceneQuery};
use crate::state::AppState;

/// `GET /api/scene/ws`: the dial's query and the upgrade of its connection,
/// bound to the row's admit, for
/// [`crate::path_gate::TenantWorkspace::op_scene_socket`].
pub async fn api_scene_ws(
    row: Row<endpoint::GetSceneWs>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<SceneQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    #[cfg(all(test, unix))]
    crate::path_gate::session::doc::wait_before_upgrade(&state).await;
    state
        .workspace
        .op_scene_socket(&state, row.admit((query, ws)))
}

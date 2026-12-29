//! The storage reset route: `POST /api/storage/reset`.
//!
//! The handler takes its row's context and the request's body, binds the
//! body to the row's admit and hands the admit to the tenant's operation.
//! The reset itself lives with the other swaps of the workspace in
//! `crate::path_gate::lifecycle::storage`.

use std::sync::Arc;

use axum::extract::State;
use axum::response::Response;

use crate::extract::Json;
use crate::path_gate::{endpoint, ResetBody, Row};
use crate::state::AppState;

/// `POST /api/storage/reset`: the request's body, bound to the row's admit,
/// for [`crate::path_gate::TenantWorkspace::op_storage_reset`].
pub async fn api_storage_reset(
    row: Row<endpoint::PostStorageReset>,
    State(state): State<Arc<AppState>>,
    Json(body): Json<ResetBody>,
) -> Response {
    state
        .workspace
        .op_storage_reset(&state, row.admit(body))
        .await
}

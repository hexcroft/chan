//! POST /api/attachments: multipart upload from the editor.
//!
//! What reads the upload's form and writes the attachment lives in [`crate::path_gate::attachments`], which describes the upload. The route's row has two arms, so its handler here hands what the request carries to the row's resolver and runs the operation of the arm the resolver picked.

use std::sync::Arc;

use axum::extract::State;
use axum::response::Response;

use crate::extract::{Multipart, Query};
use crate::path_gate::attachments::PostAttachmentsArms;
use crate::path_gate::{endpoint, Row};
use crate::routes::files::MutationWindowQuery;
use crate::state::AppState;

/// `POST /api/attachments`: the request's query and its multipart body go to
/// the row's resolver, which reads the form, and this runs the arm the
/// resolver picked. A file beside a document of the workspace is written by
/// [`crate::path_gate::TenantWorkspace::op_attach_file`] and a file of a
/// draft by [`crate::path_gate::TenantWorkspace::op_draft_attach`], each on
/// the admit that holds what the form named.
pub async fn api_post_attachment(
    row: Row<endpoint::PostAttachments>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    multipart: Multipart,
) -> Response {
    match row.resolve((window, multipart)).await {
        PostAttachmentsArms::Workspace(admit) => {
            state.workspace.op_attach_file(&state, admit).await
        }
        PostAttachmentsArms::Draft(admit) => state.workspace.op_draft_attach(&state, admit).await,
        PostAttachmentsArms::Refused(refusal) => refusal,
    }
}

//! Contact routes:
//!
//!   POST /api/contacts/import : multipart import of a contact CSV.
//!   GET  /api/contacts        : list (and filter) contact notes.
//!
//! The list route powers the editor `@` picker: caller passes an
//! optional `?q=` substring; we case-insensitive-match against
//! display title, basename, and the joined email column inside
//! SQLite (so a typed `alice` finds `alice@example.com` even when
//! the contact's display name has nothing to do with the address),
//! cap at `?limit=` (default 10), and return workspace-relative paths,
//! display labels, and the contact's email list. The wiki-link the
//! picker inserts is what re-resolves to the same Contact node on
//! the next graph pass, so the round-trip stays consistent.
//!
//! The import's handler is here: it binds the request's query and multipart body to its row's admit for the tenant's operation, [`TenantWorkspace::op_import_contacts`](crate::path_gate::TenantWorkspace::op_import_contacts), whose module describes the request and its answer.

use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use crate::error::{err_from, err_state};
use crate::extract::{Multipart, Query};
use crate::path_gate::{endpoint, Row};
use crate::routes::blocking_response;
use crate::routes::files::MutationWindowQuery;
use crate::state::AppState;

/// `POST /api/contacts/import`: the request's query and multipart body,
/// bound to the row's admit, for
/// [`TenantWorkspace::op_import_contacts`](crate::path_gate::TenantWorkspace::op_import_contacts).
pub async fn api_post_contacts_import(
    row: Row<endpoint::PostContactsImport>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<MutationWindowQuery>,
    multipart: Multipart,
) -> Response {
    state
        .workspace
        .op_import_contacts(&state, row.admit((query, multipart)))
        .await
}

#[derive(Debug, Deserialize)]
pub struct ContactsListQuery {
    /// Case-insensitive substring filter on display title + basename.
    /// Empty / absent returns the full alphabetical list, capped by
    /// `limit`.
    #[serde(default)]
    pub q: Option<String>,
    /// Result cap. The picker is fine with 10 by default; bump for
    /// power-user / debug callers.
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    10
}

pub async fn api_get_contacts(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ContactsListQuery>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let needle = q.q;
    blocking_response("contacts list", move || {
        let needle = needle.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let rows = match view.contacts_filtered(needle, q.limit) {
            Ok(v) => v,
            Err(e) => return err_from(&e),
        };
        let out: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|c| {
                // Picker rows show the title primarily; basename is the
                // fallback when the imported file has no `# H1` (rare,
                // but possible if the user edited the markdown). Emails
                // ride along so the picker can render the first one as a
                // secondary line and so the caller can confirm an
                // email-substring match. Aliases ride along so the picker
                // can show `@@<alias>` shortcuts and so the editor's
                // `@@` trigger can pick the alias to insert.
                let label = c.title.unwrap_or(c.basename);
                serde_json::json!({
                    "path": c.rel_path,
                    "label": label,
                    "emails": c.emails,
                    "aliases": c.aliases,
                })
            })
            .collect();
        Json(out).into_response()
    })
    .await
}

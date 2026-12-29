//! Drafts route: the workspace draft routes' wire types and seeds, the identity checks they share, and the routes that read drafts (the list, the terminal paths and the inspection).
//!
//! The routes that create, discard and promote a draft bind their request to their row's admit and hand it to their operation, a method of [`crate::path_gate::TenantWorkspace`].

use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::error::{err_state, refused_read};
use crate::extract::{Json, Query};
use crate::path_gate::read::{DraftSource, ReadRefused, WorkspaceReadView};
use crate::path_gate::{endpoint, Row};
use crate::routes::files::{FileIdentity, FileRoot, MutationWindowQuery};
use crate::routes::run_blocking;
use crate::state::AppState;

pub(crate) const NEW_DRAFT_CONTENT: &str = "# Draft\n";

/// Seed for a brand-new slide deck: the canonical `chan: kind: slides`
/// frontmatter block the SPA's `parseSlidesSpec` recognizes (16:9 default
/// aspect) plus a first slide heading and its page-break authoring hint, so the
/// draft opens straight into the slides layout. The primary file is still
/// `draft.md`: a deck is markdown.
pub(crate) const NEW_SLIDES_CONTENT: &str = r#"---
chan:
  kind: slides
  slides:
    aspect_ratio: "16:9"
    zoom_factor: 2
---

# Slide 1
* use `@pagebreak` on empty line to create new slide
"#;

/// Seed for a brand-new diagram: a valid, non-empty Excalidraw scene so
/// the board opens cleanly and is not treated as an empty file that
/// auto-discards on close. `ExcalidrawCanvas` parses it as an empty
/// board. The frontend mirrors this exact string as its diagram seed so
/// a never-drawn board still discards silently on close.
pub(crate) const NEW_DIAGRAM_CONTENT: &str =
    r#"{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}"#;

pub(crate) fn draft_name_from_identity(
    source: &FileIdentity,
) -> Result<&str, chan_workspace::ChanError> {
    if source.root != FileRoot::Draft {
        return Err(chan_workspace::ChanError::PathEscape);
    }
    chan_workspace::fs_ops::validate_rel(&source.path)?;
    let name = source.path.split('/').next().unwrap_or("");
    if name.is_empty() || source.path.ends_with('/') {
        return Err(chan_workspace::ChanError::PathEmpty);
    }
    Ok(name)
}

pub(crate) fn draft_id_from_identity(
    source: &FileIdentity,
) -> Result<&str, chan_workspace::ChanError> {
    source
        .draft_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or(chan_workspace::ChanError::PathEscape)
}

/// The draft file `source` names, for a read of it: its draft's name and the
/// lifetime id the request holds, or the refusal of a source that names no
/// draft file.
fn draft_source(source: &FileIdentity) -> Result<DraftSource<'_>, chan_workspace::ChanError> {
    Ok(DraftSource {
        name: draft_name_from_identity(source)?,
        id: draft_id_from_identity(source)?,
        path: &source.path,
    })
}

#[derive(Deserialize)]
pub struct DraftPathPayload {
    /// Any path inside the draft directory, usually
    /// `<drafts_dir>/<name>/draft.md`.
    pub path: String,
}

#[derive(Deserialize)]
pub struct DraftPromotePayload {
    /// Any path inside the draft directory.
    pub path: String,
    /// Workspace-relative destination. Single-file drafts save to this
    /// file; workspace drafts save to this directory.
    pub target: String,
}

#[derive(Deserialize)]
pub(crate) struct TaggedDraftSourcePayload {
    pub(crate) source: FileIdentity,
}

#[derive(Deserialize)]
pub(crate) struct TaggedDraftPromotePayload {
    pub(crate) source: FileIdentity,
    pub(crate) target: String,
}

#[derive(Serialize)]
pub struct DraftCreateResponse {
    /// Path relative to the draft capability root.
    pub path: String,
    /// Bare draft name, kept for display and name allocation.
    pub name: String,
}

#[derive(Serialize)]
pub(crate) struct TaggedDraftCreateResponse {
    #[serde(flatten)]
    pub(crate) base: DraftCreateResponse,
    pub(crate) primary: FileIdentity,
}

#[derive(Deserialize)]
pub(crate) struct DraftTerminalPathsPayload {
    sources: Vec<FileIdentity>,
}

#[derive(Serialize)]
struct DraftTerminalPath {
    source: FileIdentity,
    absolute_path: String,
}

#[derive(Serialize)]
struct DraftTerminalPathsResponse {
    paths: Vec<DraftTerminalPath>,
}

#[derive(Serialize, PartialEq, Eq, Debug)]
pub struct DraftInspectResponse {
    pub path: String,
    pub name: String,
    pub file_count: usize,
    pub dir_count: usize,
    pub total_size: u64,
    pub has_attachments: bool,
}

#[derive(Serialize)]
pub(crate) struct TaggedDraftInspectResponse {
    #[serde(flatten)]
    pub(crate) base: DraftInspectResponse,
    pub(crate) primary: FileIdentity,
}

#[derive(Serialize, PartialEq, Eq, Debug)]
pub struct DraftPromoteResponse {
    pub path: String,
    pub name: String,
    pub mode: &'static str,
}

#[derive(Serialize)]
pub(crate) struct TaggedDraftPromoteResponse {
    #[serde(flatten)]
    pub(crate) base: DraftPromoteResponse,
    pub(crate) primary: FileIdentity,
    pub(crate) target: String,
}

/// Optional body of `POST /api/drafts/new`. The plain Cmd+N path sends no
/// body at all; `kind` picks the seed content when present.
#[derive(Deserialize, Default)]
pub struct DraftCreatePayload {
    /// `"slides"` seeds a slide deck; absent seeds a markdown draft.
    #[serde(default)]
    kind: Option<String>,
}

/// Resolve the `draft.md` seed for a create-draft request body. An empty
/// body or an omitted `kind` seeds the markdown draft; `{"kind":"slides"}`
/// seeds the slide deck. Anything else is a client error, refused before
/// touching the workspace.
pub(crate) fn draft_seed_for_body(body: &[u8]) -> Result<&'static str, String> {
    if body.is_empty() {
        return Ok(NEW_DRAFT_CONTENT);
    }
    let payload: DraftCreatePayload =
        serde_json::from_slice(body).map_err(|e| format!("invalid create-draft body: {e}"))?;
    match payload.kind.as_deref() {
        None => Ok(NEW_DRAFT_CONTENT),
        Some("slides") => Ok(NEW_SLIDES_CONTENT),
        Some(other) => Err(format!(
            "unknown draft kind {other:?} (expected \"slides\")"
        )),
    }
}

/// `POST /api/drafts/new`: the request's query and body, bound to the row's
/// admit, for [`crate::path_gate::TenantWorkspace::op_draft_create`].
pub async fn api_create_draft(
    row: Row<endpoint::PostDraftsNew>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    body: crate::extract::Bytes,
) -> Response {
    state
        .workspace
        .op_draft_create(&state, row.admit((window, body)))
        .await
}

/// `POST /api/diagrams/new`: the request's query, bound to the row's admit,
/// for [`crate::path_gate::TenantWorkspace::op_diagram_create`].
pub async fn api_create_diagram(
    row: Row<endpoint::PostDiagramsNew>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
) -> Response {
    state
        .workspace
        .op_diagram_create(&state, row.admit(window))
        .await
}

/// `POST /api/drafts/discard`: the request's query and body, bound to the
/// row's admit, for [`crate::path_gate::TenantWorkspace::op_draft_discard`].
pub async fn api_discard_draft(
    row: Row<endpoint::PostDraftsDiscard>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(payload): Json<TaggedDraftSourcePayload>,
) -> Response {
    state
        .workspace
        .op_draft_discard(&state, row.admit((window, payload)))
        .await
}

/// `POST /api/drafts/promote`: the request's query and body, bound to the
/// row's admit, for [`crate::path_gate::TenantWorkspace::op_promote_draft`].
pub async fn api_promote_draft(
    row: Row<endpoint::PostDraftsPromote>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(payload): Json<TaggedDraftPromotePayload>,
) -> Response {
    state
        .workspace
        .op_promote_draft(&state, row.admit((window, payload)))
        .await
}

/// List healthy sidecar drafts and their non-fatal preflight warnings in one read.
pub async fn api_list_drafts(State(state): State<Arc<AppState>>) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("list drafts", move || view.draft_rows()).await;
    match result {
        Ok(Ok(out)) => Json(out).into_response(),
        Ok(Err(refused)) => refused_read(&refused),
        Err(failed) => failed.into_response(),
    }
}

/// Resolve terminal-facing absolute paths only after each draft file is validated.
pub async fn api_draft_terminal_paths(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<DraftTerminalPathsPayload>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("draft terminal paths", move || {
        terminal_paths_sync(&view, payload.sources)
    })
    .await;
    match result {
        Ok(Ok(out)) => Json(out).into_response(),
        Ok(Err(refused)) => refused_read(&refused),
        Err(failed) => failed.into_response(),
    }
}

fn terminal_paths_sync(
    view: &WorkspaceReadView,
    sources: Vec<FileIdentity>,
) -> Result<DraftTerminalPathsResponse, ReadRefused<chan_workspace::ChanError>> {
    // The sources are taken in order, and the first that is refused is the
    // answer: one that names no draft file ends the request only once
    // every source before it has resolved.
    let mut named = Vec::with_capacity(sources.len());
    let mut invalid = None;
    for source in &sources {
        match draft_source(source) {
            Ok(source) => named.push(source),
            Err(error) => {
                invalid = Some(error);
                break;
            }
        }
    }
    let absolute = view.draft_terminal_paths(&named)?;
    if let Some(error) = invalid {
        return Err(ReadRefused::Failed(error));
    }
    let paths = sources
        .into_iter()
        .zip(absolute)
        .map(|(source, absolute_path)| DraftTerminalPath {
            source,
            absolute_path,
        })
        .collect();
    Ok(DraftTerminalPathsResponse { paths })
}

pub async fn api_inspect_draft(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<TaggedDraftSourcePayload>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("inspect draft", move || {
        inspect_draft_sync(&view, &payload.source)
    })
    .await;

    match result {
        Ok(Ok(out)) => Json(out).into_response(),
        Ok(Err(refused)) => refused_read(&refused),
        Err(failed) => failed.into_response(),
    }
}

pub(crate) fn inspect_draft_sync(
    view: &WorkspaceReadView,
    source: &FileIdentity,
) -> Result<TaggedDraftInspectResponse, ReadRefused<chan_workspace::ChanError>> {
    let named = draft_source(source).map_err(ReadRefused::Failed)?;
    let (name, id) = (named.name, named.id);
    let info = view.inspect_draft_source(named)?;
    let primary = FileIdentity::draft(format!("{name}/{}", info.primary_path), id.to_string());
    Ok(TaggedDraftInspectResponse {
        base: DraftInspectResponse {
            path: primary.path.clone(),
            name: name.to_string(),
            file_count: info.file_count,
            dir_count: info.dir_count,
            total_size: info.total_size,
            has_attachments: info.has_attachments,
        },
        primary,
    })
}

pub(crate) fn promote_mode_label(mode: chan_workspace::DraftPromoteMode) -> &'static str {
    match mode {
        chan_workspace::DraftPromoteMode::File => "file",
        chan_workspace::DraftPromoteMode::DirectoryCreated => "directory_created",
        chan_workspace::DraftPromoteMode::DirectoryMerged => "directory_merged",
    }
}

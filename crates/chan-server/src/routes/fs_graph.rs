//! `GET /api/fs-graph`: the filesystem graph route and its wire types.
//!
//! The graph is the shape of the tree under the workspace root:
//! directories, files, symlinks, hardlinks, and ghost nodes (broken or
//! outside-workspace symlink targets, plus special files like FIFOs and
//! sockets that the content index deliberately drops). It is distinct from
//! `/api/graph`, which describes the semantic graph built from markdown
//! content.
//!
//! The walks that fill these types read the workspace root, so they live
//! under the path gate, in `path_gate::read`, and the handler reaches them
//! through the read view.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::error::{err, err_code, err_state};
use crate::extract::Query;
use crate::path_gate::read::ReadRefused;
use crate::routes::run_blocking;
use crate::state::AppState;

#[derive(Deserialize)]
pub struct FsGraphParams {
    /// `file` or `directory`. Default `directory` so a bare
    /// `/api/fs-graph?path=...` is the common case (workspace overview /
    /// directory snapshot).
    #[serde(default = "default_scope")]
    scope: FsGraphScope,
    /// Workspace-relative target. Empty / missing / `/` means the workspace
    /// root. Path is lexical: leading slash is trimmed,
    /// `..`-traversal is rejected before any I/O.
    #[serde(default)]
    path: String,
    /// For scope=directory: how many levels of children to walk.
    /// Depth 1 means direct children only. The walk clamps it to its bound.
    /// Ignored for scope=file (always returns the file and its
    /// parent / symlink target).
    #[serde(default = "default_depth")]
    depth: usize,
    /// Opaque continuation token from a previous paged response's
    /// `cursor`. Absent on the first request of a paged walk. Bound to
    /// the `(scope, path, depth)` it was issued for; a mismatch is a
    /// 400 so the caller restarts from no cursor.
    #[serde(default)]
    cursor: Option<String>,
    /// Switches on paged delivery: the response is bounded to one batch
    /// (`limit` nodes, clamped to the walk's batch bounds)
    /// plus a `cursor` to fetch the next. Absent (and no `cursor`) selects the
    /// whole-scope walk the depth-cap probe relies on.
    #[serde(default)]
    limit: Option<usize>,
}

fn default_scope() -> FsGraphScope {
    FsGraphScope::Directory
}

fn default_depth() -> usize {
    1
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FsGraphScope {
    File,
    Directory,
}

impl FsGraphScope {
    pub(crate) fn label(self) -> &'static str {
        match self {
            FsGraphScope::File => "file",
            FsGraphScope::Directory => "directory",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct FsGraphResponse {
    /// Workspace root absolute path, identical to what `/api/workspace`
    /// reports. Included so the frontend can render breadcrumbs
    /// without a follow-up call.
    pub root: String,
    pub scope: &'static str,
    /// The request's `path` after lexical normalization (empty means
    /// workspace root).
    pub path: String,
    /// The effective directory depth used. For scope=file this is always
    /// 0 (the file plus its parent / target are the response).
    pub depth: usize,
    pub nodes: Vec<NodeView>,
    pub edges: Vec<EdgeView>,
    /// True when the walker hit its node cap and stopped early. Callers
    /// should narrow the scope or reduce depth. Paged responses never
    /// truncate (paging is the answer to largeness); they hand back a
    /// `cursor` instead.
    pub truncated: bool,
    /// Opaque continuation token. `Some` only on a paged response with
    /// more batches to come; `None` on the final paged batch and on
    /// every non-paged whole-scope response. Callers must not parse it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// True when no more batches remain: the final paged batch, or any
    /// non-paged whole-scope response. Always present so a paged client
    /// has an unambiguous stop signal.
    pub done: bool,
}

/// Node identifier shape:
///
///   - In-workspace entries: workspace-relative POSIX path. Workspace root is
///     the empty string.
///   - Outside-workspace symlink targets: `outside:<symlink-src>` where
///     `<symlink-src>` is the workspace-relative source path. Stable
///     within a response so the frontend can hang labels off it; not
///     suitable as a long-term identifier across responses since the
///     symlink's target may change.
///   - In-workspace missing targets: workspace-relative POSIX path of the
///     would-be file. Marked `broken: true`.
#[derive(Debug, Clone, Serialize)]
pub struct NodeView {
    pub id: String,
    pub kind: &'static str,
    /// Basename for the file / directory. For ghost-outside nodes
    /// this is the literal `readlink` target so the frontend can
    /// show something meaningful.
    pub name: String,
    /// Workspace-relative path (POSIX). Same as `id` for in-workspace nodes;
    /// empty for outside-workspace ghosts.
    pub path: String,
    /// File size in bytes (regular files only; 0 for everything
    /// else).
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_class: Option<chan_workspace::PathClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<chan_workspace::PathPermission>,
    #[serde(skip_serializing_if = "is_one")]
    pub link_count: u64,
    /// The value the nodes of one file share when it has more than one link:
    /// a keyed hash of the file's identity, which says equality and nothing
    /// else. A paged directory walk carries it and no other answer does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_group: Option<String>,
    /// Last-modified time in unix seconds, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    /// Raw `readlink` target for symlink nodes. None for other kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// True for symlink targets that point outside the workspace root.
    /// Never traversed.
    #[serde(skip_serializing_if = "is_false")]
    pub outside: bool,
    /// True for ghost nodes that represent missing in-workspace targets
    /// (broken `readlink`) or unreadable entries.
    #[serde(skip_serializing_if = "is_false")]
    pub broken: bool,
    /// True for symlink nodes whose target resolves outside the workspace.
    #[serde(skip_serializing_if = "is_false")]
    pub target_escapes_workspace: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_one(n: &u64) -> bool {
    *n == 1
}

#[derive(Debug, Clone, Serialize)]
pub struct EdgeView {
    pub source: String,
    pub target: String,
    pub kind: &'static str,
}

#[derive(Debug)]
pub struct FsGraphError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
    pub(crate) code: Option<&'static str>,
}

impl FsGraphError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
        }
    }

    pub(crate) fn into_response(self) -> Response {
        match self.code {
            Some(code) => err_code(self.status, self.message, code, serde_json::json!({})),
            None => err(self.status, self.message),
        }
    }
}

impl std::fmt::Display for FsGraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for FsGraphError {}

pub async fn api_fs_graph(
    State(state): State<Arc<AppState>>,
    Query(p): Query<FsGraphParams>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(error) => return err_state(&error),
    };
    let result = run_blocking("filesystem graph", move || {
        view.fs_graph(p.scope, &p.path, p.depth, p.cursor.as_deref(), p.limit)
    })
    .await;
    match result {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(ReadRefused::Stale(error))) => err_state(&error),
        Ok(Err(ReadRefused::Failed(e))) => e.into_response(),
        Err(failed) => failed.into_response(),
    }
}

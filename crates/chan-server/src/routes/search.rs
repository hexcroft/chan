//! Filename + content search and indexer status/rebuild.
//!
//! `/api/search/files` scans `list_tree` for exact-basename missing-file
//! recovery candidates. `/api/search/content` defers to
//! `Workspace::search`: BM25, or hybrid (BM25 + dense, RRF-fused) when
//! the workspace opted in via `semantic_enabled` and the embedding model
//! is on disk. `/api/index/status` and `/api/index/rebuild` surface the
//! background indexer's state machine.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_workspace::{
    fs_ops, EffectiveSearchMode, SearchMode, SearchOpts, TreeEntry, WorkspaceReadiness,
    WorkspaceSearchRequest,
};
use serde::{Deserialize, Serialize};

use crate::error::{err, err_from, err_state};
use crate::extract::{Json, Query, Rejection};
use crate::path_gate::indexer::spine::{
    parent_dir, IndexingDirectoryState, IndexingStateNode, Mode, Scan,
};
use crate::path_gate::indexer::IndexStatus;
use crate::path_gate::{endpoint, Row};
use crate::routes::blocking_response;
use crate::state::AppState;
use crate::stream_bridge::{BridgeSender, StreamBridge};

/// Missing-file recovery params. `q` is the complete basename.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSearchParams {
    #[serde(default)]
    q: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
}

fn default_search_limit() -> usize {
    50
}

const MAX_FILE_SEARCH_LIMIT: usize = 50;

/// Ceiling on the caller-supplied `/api/search/content` limit. The value
/// reaches `TopDocs::with_limit`, which allocates in proportion to it, and
/// drives the O(n*limit) dedup in `collapse_hits_by_file`, so an unclamped
/// client number is an abort waiting to happen. 200 is the same ceiling
/// `expanded_content_candidate_limit` already applies to the widened
/// candidate pool it derives from this value.
const MAX_CONTENT_SEARCH_LIMIT: u32 = 200;

fn filename_recovery(
    workspace: &chan_workspace::Workspace,
    basename: &str,
    limit: usize,
) -> chan_workspace::Result<Vec<TreeEntry>> {
    filename_recovery_with_contact_paths(workspace, basename, limit, || {
        Ok(workspace
            .contacts()?
            .into_iter()
            .map(|contact| contact.rel_path)
            .collect())
    })
}

fn filename_recovery_with_contact_paths(
    workspace: &chan_workspace::Workspace,
    basename: &str,
    limit: usize,
    load_contact_paths: impl FnOnce() -> chan_workspace::Result<BTreeSet<String>>,
) -> chan_workspace::Result<Vec<TreeEntry>> {
    let tree = workspace.list_tree()?;
    let contact_paths = load_contact_paths()?;
    let mut hits: Vec<TreeEntry> = tree
        .into_iter()
        .filter(|entry| {
            !entry.is_dir
                && Path::new(&entry.path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    == Some(basename)
                && !contact_paths.contains(&entry.path)
        })
        .collect();
    hits.sort_by(|left, right| left.path.cmp(&right.path));
    hits.truncate(limit.min(MAX_FILE_SEARCH_LIMIT));
    Ok(hits)
}

/// Exact-basename lookup for missing-file reopen suggestions.
pub async fn api_search_files(
    State(state): State<Arc<AppState>>,
    Query(p): Query<FileSearchParams>,
) -> Response {
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    blocking_response("file search", move || {
        match filename_recovery(&workspace, &p.q, p.limit) {
            Ok(hits) => Json(hits).into_response(),
            Err(error) => err_from(&error),
        }
    })
    .await
}

#[derive(Deserialize)]
pub struct ContentSearchParams {
    #[serde(default)]
    q: String,
    #[serde(default = "default_content_limit")]
    limit: u32,
    /// Optional subdir scope (POSIX rel path under the workspace root).
    /// Mirrors chan-workspace's `SearchOpts::scope`.
    #[serde(default)]
    scope: Option<String>,
}

fn default_content_limit() -> u32 {
    20
}

/// `/api/search/content` view. The search index can return multiple
/// matching chunks/headings per file; the UI wants one row per file,
/// carrying the best-ranked heading/snippet for that path.
#[derive(Serialize)]
struct ContentSearchResponse {
    /// Compatibility projection of `readiness`: false during workspace
    /// recovery, and also false if the selected search mode degraded.
    ready: bool,
    readiness: WorkspaceReadiness,
    /// Mode actually used: "bm25" (tantivy) or "hybrid" (BM25 + dense,
    /// RRF-fused). Hybrid is selected when the workspace opted in via
    /// `semantic_enabled` and the embedding model is on disk; otherwise
    /// the query is BM25-only. The value is the mode the facade actually
    /// ran, which collapses to "bm25" on a build without `embeddings`.
    mode: &'static str,
    hits: Vec<ContentHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct ContentHit {
    path: String,
    chunk_id: String,
    heading: String,
    start_line: u32,
    snippet: String,
    score: f32,
}

fn legacy_search_mode(mode: EffectiveSearchMode) -> SearchMode {
    match mode {
        EffectiveSearchMode::Hybrid => SearchMode::Hybrid,
        EffectiveSearchMode::NotRun | EffectiveSearchMode::Bm25 => SearchMode::Bm25,
    }
}

pub async fn api_search_content(
    State(state): State<Arc<AppState>>,
    Query(p): Query<ContentSearchParams>,
) -> Response {
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    search_content_with_mode_resolver(workspace, p, |workspace| {
        Ok((
            legacy_search_mode(workspace.effective_search_mode()?),
            workspace.readiness(),
        ))
    })
    .await
}

async fn search_content_with_mode_resolver(
    workspace: Arc<chan_workspace::Workspace>,
    p: ContentSearchParams,
    resolve_mode: impl FnOnce(
            &chan_workspace::Workspace,
        ) -> chan_workspace::Result<(SearchMode, WorkspaceReadiness)>
        + Send
        + 'static,
) -> Response {
    let response_limit = normalized_content_limit(p.limit);
    blocking_response("content search", move || {
        // Effective mode reads disk-backed configuration. Resolve it with
        // readiness and search in this one blocking operation.
        let (mode, readiness) = match resolve_mode(&workspace) {
            Ok(snapshot) => snapshot,
            Err(error) => return err_from(&error),
        };
        if !readiness.is_ready() || p.q.trim().is_empty() {
            return Json(ContentSearchResponse {
                ready: readiness.is_ready(),
                readiness,
                mode: mode.label(),
                hits: Vec::new(),
            })
            .into_response();
        }
        let opts = SearchOpts {
            mode,
            limit: expanded_content_candidate_limit(response_limit),
            scope: p.scope,
        };
        let results = match workspace.search(&p.q, &opts) {
            Ok(r) => r,
            Err(e) => return err_from(&e),
        };
        let hits = collapse_hits_by_file(
            results.hits.into_iter().map(ContentHit::from),
            response_limit,
        );
        let readiness = workspace.readiness();
        if !readiness.is_ready() {
            return Json(ContentSearchResponse {
                ready: false,
                readiness,
                mode: results.mode,
                hits: Vec::new(),
            })
            .into_response();
        }
        Json(ContentSearchResponse {
            ready: results.ready,
            readiness,
            mode: results.mode,
            hits,
        })
        .into_response()
    })
    .await
}

/// Unified bounded retrieval and traversal. Syntactic JSON failures are HTTP
/// 400; structured core request/selector failures remain HTTP 200 alongside
/// successful partial fields.
pub async fn api_search_workspace(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<WorkspaceSearchRequest>, Rejection>,
) -> Response {
    let Json(request) = match payload {
        Ok(payload) => payload,
        Err(rejection) => {
            return crate::error::err(StatusCode::BAD_REQUEST, rejection.body_text());
        }
    };
    let workspace = match state.try_workspace() {
        Ok(workspace) => workspace,
        Err(error) => return err_state(&error),
    };
    blocking_response("workspace search", move || {
        match workspace.workspace_search(&request) {
            Ok(result) => Json(result).into_response(),
            Err(error) => err_from(&error),
        }
    })
    .await
}

impl From<chan_workspace::Hit> for ContentHit {
    fn from(h: chan_workspace::Hit) -> Self {
        Self {
            path: h.path,
            chunk_id: h.chunk_id,
            heading: h.heading,
            start_line: u32::try_from(h.start_line).unwrap_or(u32::MAX),
            snippet: h.snippet,
            score: h.score,
        }
    }
}

fn normalized_content_limit(limit: u32) -> u32 {
    if limit == 0 {
        default_content_limit()
    } else {
        limit.min(MAX_CONTENT_SEARCH_LIMIT)
    }
}

fn expanded_content_candidate_limit(limit: u32) -> u32 {
    let widened = limit.saturating_mul(8);
    let cap = limit.max(200);
    widened.min(cap)
}

/// Collapse score-descending search hits to the best hit per file.
fn collapse_hits_by_file<I>(hits: I, limit: u32) -> Vec<ContentHit>
where
    I: IntoIterator<Item = ContentHit>,
{
    let mut out: Vec<ContentHit> = Vec::new();
    for hit in hits {
        if out.iter().any(|existing| existing.path == hit.path) {
            continue;
        }
        out.push(hit);
        if out.len() >= limit as usize {
            break;
        }
    }
    out
}

/// Index status snapshot. Reads the live `IndexStatus` from the
/// background indexer; shape mirrors the frontend's IndexStatus
/// tagged union (Settings -> Search index). The indexer flips
/// the snapshot to Building / Reindexing while a pass is in
/// flight and to Idle (with chunk + vector counts plus the
/// embedding model id) when it settles.
pub async fn api_index_status(State(state): State<Arc<AppState>>) -> Response {
    match state.try_workspace_and_indexer() {
        Ok((workspace, indexer)) => {
            let readiness = workspace.readiness();
            Json(IndexStatusResponse {
                status: indexer.snapshot(),
                readiness,
            })
            .into_response()
        }
        Err(error) => err_state(&error),
    }
}

#[derive(Debug, Clone, Serialize)]
struct IndexStatusResponse {
    #[serde(flatten)]
    status: IndexStatus,
    readiness: WorkspaceReadiness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexingStateResponse {
    root: String,
    nodes: Vec<IndexingStateNode>,
    readiness: WorkspaceReadiness,
}

/// The JSON view keeps the `open` query for level-by-level readers. A
/// streaming reader gets the full directory tree once, then sends the last
/// completed revision for activity and coverage updates.
pub async fn api_indexing_state(
    State(state): State<Arc<AppState>>,
    RawQuery(query): RawQuery,
    headers: axum::http::HeaderMap,
) -> Response {
    let (workspace, indexer) = match state.try_workspace_and_indexer() {
        Ok(pair) => pair,
        Err(e) => return err_state(&e),
    };
    let mut stream = false;
    let mut since = None;
    for (name, value) in
        url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes())
    {
        match name.as_ref() {
            "stream" => stream = value == "1",
            "since" => since = Some(value.into_owned()),
            _ => {}
        }
    }
    let scan = indexer.spine.acquire(stream).await;
    let status = indexer.snapshot();
    let readiness = workspace.readiness();
    if stream {
        let mut bridge = StreamBridge::spawn(state.bulk_transfer.stall_signal(), move |frames| {
            let result = stream_spine(
                scan,
                &workspace,
                status,
                readiness,
                since.as_deref(),
                frames,
            );
            if let Err(error) = result {
                if !matches!(error, chan_workspace::ChanError::Cancelled) {
                    let _ = send_event(
                        frames,
                        SpineEvent::Error {
                            error: error.to_string(),
                        },
                    );
                }
            }
        });
        let Some(first) = bridge.first().await else {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "indexing stream ended before metadata".into(),
            );
        };
        return super::graph::node_stream_response(
            bridge.into_stream(first, std::convert::identity),
            super::graph::accepts_gzip(&headers),
        );
    }
    let opened = opened_dirs(query.as_deref());
    blocking_response("indexing state", move || {
        let answer = match scan.load(&workspace, None, |_| Ok(()), |_| Ok(()), || false) {
            Ok(answer) => answer,
            Err(error) => return err_from(&error),
        };
        let (_, current) = current_activity(&workspace, &status, readiness);
        Json(levels(&answer.snapshot.nodes, &opened, current, readiness)).into_response()
    })
    .await
}

fn opened_dirs(query: Option<&str>) -> BTreeSet<String> {
    url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "open")
        .map(|(_, dir)| dir.into_owned())
        .collect()
}

fn levels(
    nodes: &[IndexingStateNode],
    opened: &BTreeSet<String>,
    current: Option<&str>,
    readiness: WorkspaceReadiness,
) -> IndexingStateResponse {
    let nodes = nodes
        .iter()
        .filter(|node| {
            let parent = parent_dir(&node.path);
            parent.is_empty() || opened.contains(parent)
        })
        .map(|node| {
            let mut copy = node.clone();
            if current.is_some_and(|file| {
                !file.is_empty()
                    && (node.path.is_empty()
                        || file
                            .strip_prefix(&node.path)
                            .is_some_and(|suffix| suffix.starts_with('/')))
            }) {
                copy.state = IndexingDirectoryState::Indexing;
            }
            copy
        })
        .collect();
    IndexingStateResponse {
        root: String::new(),
        nodes,
        readiness,
    }
}

/// A batch carries the most recent file, while a scan or recovery can
/// have no path at all. Neither changes a directory's committed coverage.
fn activity(status: &IndexStatus, readiness: WorkspaceReadiness) -> (&'static str, Option<&str>) {
    match status {
        IndexStatus::Building { file, .. } if file.is_empty() => ("scanning", None),
        IndexStatus::Building { file, .. } | IndexStatus::Reindexing { file } => (
            "indexing",
            fs_ops::is_indexable_text(file).then_some(file.as_str()),
        ),
        IndexStatus::Idle {
            embedding: Some(progress),
            ..
        } => (
            "embedding",
            progress.file.as_deref().filter(|file| !file.is_empty()),
        ),
        IndexStatus::Idle { .. } if !readiness.is_ready() => ("scanning", None),
        IndexStatus::Idle { .. } => ("idle", None),
        IndexStatus::Error { .. } => ("error", None),
    }
}

/// A watcher can be forgetting a path already gone, or the last file
/// reported by a slow batch can have vanished since its progress tick.
fn current_activity<'a>(
    workspace: &chan_workspace::Workspace,
    status: &'a IndexStatus,
    readiness: WorkspaceReadiness,
) -> (&'static str, Option<&'a str>) {
    let (stage, file) = activity(status, readiness);
    let file = file.filter(|path| {
        workspace.scope_policy().includes(path, false)
            && matches!(
                workspace.classify_workspace_path(path),
                Ok(chan_workspace::WorkspacePath::Regular(_))
            )
    });
    (stage, file)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SpineEvent<'a> {
    Meta {
        root: &'a str,
        mode: Mode,
        activity: &'a str,
        file: Option<&'a str>,
    },
    Nodes {
        nodes: &'a [IndexingStateNode],
    },
    Done {
        revision: &'a str,
    },
    Error {
        error: String,
    },
}

fn send_event(frames: &BridgeSender<Bytes>, event: SpineEvent<'_>) -> chan_workspace::Result<()> {
    let mut line = serde_json::to_vec(&event)
        .map_err(|e| chan_workspace::ChanError::Io(format!("indexing stream: {e}")))?;
    line.push(b'\n');
    if !frames.send(Bytes::from(line)) {
        return Err(chan_workspace::ChanError::Cancelled);
    }
    Ok(())
}

fn stream_spine(
    scan: Scan,
    workspace: &chan_workspace::Workspace,
    status: IndexStatus,
    readiness: WorkspaceReadiness,
    since: Option<&str>,
    frames: &BridgeSender<Bytes>,
) -> chan_workspace::Result<()> {
    const BATCH: usize = 128;
    let (activity, file) = current_activity(workspace, &status, readiness);
    let mut pending = Vec::with_capacity(BATCH);
    let flush = |batch: &mut Vec<IndexingStateNode>| -> chan_workspace::Result<()> {
        if !batch.is_empty() {
            send_event(frames, SpineEvent::Nodes { nodes: batch })?;
            batch.clear();
        }
        Ok(())
    };
    let mut seen = 0;
    let mut last = std::time::Instant::now();
    let answer = scan.load(
        workspace,
        since,
        |mode| {
            send_event(
                frames,
                SpineEvent::Meta {
                    root: "",
                    mode,
                    activity,
                    file,
                },
            )
        },
        |path| {
            let Some(path) = path else {
                return flush(&mut pending);
            };
            pending.push(IndexingStateNode::pending(path.to_owned()));
            seen += 1;
            if seen <= 2
                || pending.len() == BATCH
                || last.elapsed() >= std::time::Duration::from_millis(50)
            {
                flush(&mut pending)?;
                last = std::time::Instant::now();
            }
            Ok(())
        },
        || frames.is_closed(),
    )?;
    flush(&mut pending)?;
    if answer.mode != Mode::Unchanged {
        for (i, node) in answer.snapshot.nodes.iter().enumerate() {
            if frames.is_closed() {
                return Err(chan_workspace::ChanError::Cancelled);
            }
            if answer.mode == Mode::Patch
                && answer.previous.as_ref().and_then(|old| old.nodes.get(i)) == Some(node)
            {
                continue;
            }
            if seen > 0 && node.children_count == 0 && node.indexable_files == 0 {
                continue;
            }
            pending.push(node.clone());
            if pending.len() == BATCH {
                flush(&mut pending)?;
            }
        }
        flush(&mut pending)?;
    }
    send_event(
        frames,
        SpineEvent::Done {
            revision: &answer.snapshot.revision,
        },
    )
}

/// Trigger a full reindex of the workspace (search + graph). Routed
/// through the background indexer's coordinator so the request
/// coalesces with anything already queued and the status
/// snapshot transitions cleanly through Building -> Idle.
/// Returns 202 Accepted: the work runs in the background and
/// progress is observable via `/api/index/status`.
pub async fn api_index_rebuild(
    row: Row<endpoint::PostIndexRebuild>,
    State(state): State<Arc<AppState>>,
) -> Response {
    match state.workspace.op_request_rebuild(row.admit(())) {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"queued": true})),
        )
            .into_response(),
        Err(refused) => refused.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use tempfile::TempDir;
    use tower::ServiceExt;

    use crate::state::test_support::workspace_app_state;
    use crate::state::AppState;

    fn hit(path: &str, heading: &str, score: f32) -> ContentHit {
        ContentHit {
            path: path.to_string(),
            chunk_id: format!("{path}:{heading}"),
            heading: heading.to_string(),
            start_line: 1,
            snippet: heading.to_string(),
            score,
        }
    }

    #[test]
    fn collapse_hits_by_file_keeps_first_ranked_heading() {
        let hits = collapse_hits_by_file(
            vec![
                hit("a.md", "best", 10.0),
                hit("b.md", "only", 8.0),
                hit("a.md", "lower", 2.0),
            ],
            20,
        );

        assert_eq!(
            hits,
            vec![hit("a.md", "best", 10.0), hit("b.md", "only", 8.0)]
        );
    }

    #[test]
    fn collapse_hits_by_file_honors_limit_after_dedup() {
        let hits = collapse_hits_by_file(
            vec![
                hit("a.md", "best", 10.0),
                hit("a.md", "lower", 2.0),
                hit("b.md", "next", 1.0),
            ],
            1,
        );

        assert_eq!(hits, vec![hit("a.md", "best", 10.0)]);
    }

    #[test]
    fn normalized_content_limit_clamps_the_client_value() {
        assert_eq!(normalized_content_limit(0), default_content_limit());
        assert_eq!(normalized_content_limit(50), 50);
        assert_eq!(normalized_content_limit(200), MAX_CONTENT_SEARCH_LIMIT);
        assert_eq!(normalized_content_limit(100_000), MAX_CONTENT_SEARCH_LIMIT);
        assert_eq!(normalized_content_limit(u32::MAX), MAX_CONTENT_SEARCH_LIMIT);
    }

    #[test]
    fn expanded_content_candidate_limit_broadens_small_queries() {
        assert_eq!(normalized_content_limit(0), default_content_limit());
        assert_eq!(expanded_content_candidate_limit(20), 160);
        assert_eq!(expanded_content_candidate_limit(50), 200);
        assert_eq!(expanded_content_candidate_limit(500), 500);
    }

    fn tree_entry(path: &str, is_dir: bool) -> (String, bool) {
        (path.to_owned(), is_dir)
    }

    fn build_indexing_state(
        entries: &[(String, bool)],
        indexed: &[&str],
        current: Option<&str>,
        opened: &[&str],
    ) -> IndexingStateResponse {
        let nodes = crate::path_gate::indexer::spine::walk(
            Vec::new(),
            entries.iter().cloned(),
            &mut indexed.iter().map(|path| path.to_string()).collect(),
            |_| Ok(()),
            || false,
        )
        .unwrap();
        levels(
            &nodes,
            &opened.iter().map(|dir| dir.to_string()).collect(),
            current,
            WorkspaceReadiness::default(),
        )
    }

    #[test]
    fn indexing_state_keeps_coverage_when_no_file_identifies_the_activity() {
        use crate::path_gate::indexer::EmbedProgress;
        let entries = vec![
            tree_entry("notes", true),
            tree_entry("notes/current.md", false),
            tree_entry("notes2", true),
            tree_entry("notes2/done.txt", false),
            tree_entry("assets", true),
            tree_entry("assets/logo.png", false),
        ];
        let embed = |file| IndexStatus::Idle {
            indexed_docs: 2,
            indexed_vectors: 0,
            model: String::new(),
            embedding: Some(EmbedProgress {
                done: 1,
                total: 2,
                file,
            }),
        };
        let current = "notes/current.md";
        for (status, phase, file) in [
            (
                IndexStatus::Building {
                    current: 0,
                    total: 0,
                    file: String::new(),
                },
                "scanning",
                None,
            ),
            (
                IndexStatus::Reindexing {
                    file: current.into(),
                },
                "indexing",
                Some(current),
            ),
            (embed(Some(current.into())), "embedding", Some(current)),
            (embed(None), "embedding", None),
        ] {
            assert_eq!(
                activity(&status, WorkspaceReadiness::default()),
                (phase, file)
            );
            let response = build_indexing_state(&entries, &[current, "notes2/done.txt"], file, &[]);
            let state = if file.is_some() {
                IndexingDirectoryState::Indexing
            } else {
                IndexingDirectoryState::Indexed
            };
            assert_eq!(state_of(&response, ""), Some(state));
            assert_eq!(state_of(&response, "notes"), Some(state));
            assert_eq!(
                state_of(&response, "notes2"),
                Some(IndexingDirectoryState::Indexed)
            );
            assert_eq!(
                state_of(&response, "assets"),
                Some(IndexingDirectoryState::Pending)
            );
            assert_eq!(response.nodes[0].indexed_files, 2);
            assert_eq!(response.nodes[0].indexable_files, 2);
            assert_eq!(response.nodes[0].children_count, 3);
        }
    }

    fn listed(response: &IndexingStateResponse) -> Vec<&str> {
        response
            .nodes
            .iter()
            .map(|node| node.path.as_str())
            .collect()
    }

    fn state_of(response: &IndexingStateResponse, path: &str) -> Option<IndexingDirectoryState> {
        response
            .nodes
            .iter()
            .find(|node| node.path == path)
            .map(|node| node.state)
    }

    /// The response lists levels: the root's always, and a directory's only
    /// when the request names it. A name with no such directory adds
    /// nothing, and a named directory lists its level whether or not its
    /// parent's level lists it.
    #[test]
    fn indexing_state_lists_the_root_level_and_each_opened_directory() {
        let entries = vec![
            tree_entry("docs", true),
            tree_entry("docs/api", true),
            tree_entry("docs/api/v1", true),
            tree_entry("docs/api/v1/a.md", false),
            tree_entry("docs/guide", true),
            tree_entry("docs/guide/b.md", false),
            tree_entry("notes", true),
            tree_entry("notes/deep", true),
            tree_entry("notes/deep/c.md", false),
        ];
        let build = |opened: &[&str]| build_indexing_state(&entries, &[], None, opened);

        assert_eq!(listed(&build(&[])), ["", "docs", "notes"]);
        assert_eq!(
            listed(&build(&["docs"])),
            ["", "docs", "docs/api", "docs/guide", "notes"]
        );
        assert_eq!(
            listed(&build(&["docs", "docs/api", "gone"])),
            ["", "docs", "docs/api", "docs/api/v1", "docs/guide", "notes"]
        );
        assert_eq!(
            listed(&build(&["docs/api"])),
            ["", "docs", "docs/api/v1", "notes"]
        );
        // A listed directory still counts the directories it holds, which is
        // how the slide tells one that opens from one that does not.
        let root_level = build(&[]);
        let docs = root_level
            .nodes
            .iter()
            .find(|node| node.path == "docs")
            .unwrap();
        assert_eq!(docs.children_count, 2);
    }

    /// A closed directory is the only node the slide draws for its subtree,
    /// so its state has to answer for files any number of levels down.
    #[test]
    fn indexing_state_of_a_closed_directory_covers_its_subtree() {
        let entries = vec![
            tree_entry("docs", true),
            tree_entry("docs/top.md", false),
            tree_entry("docs/api", true),
            tree_entry("docs/api/v1", true),
            tree_entry("docs/api/v1/deep.md", false),
            tree_entry("notes", true),
            tree_entry("notes/done.md", false),
        ];
        let build = |indexed: &[&str], current_file: Option<&str>| {
            build_indexing_state(&entries, indexed, current_file, &[])
        };

        // Its own file is indexed and one three levels down is not.
        let pending = build(&["docs/top.md", "notes/done.md"], None);
        assert_eq!(listed(&pending), ["", "docs", "notes"]);
        assert_eq!(
            state_of(&pending, "docs"),
            Some(IndexingDirectoryState::Pending)
        );
        assert_eq!(
            state_of(&pending, "notes"),
            Some(IndexingDirectoryState::Indexed)
        );

        let indexing = build(
            &["docs/top.md", "notes/done.md"],
            Some("docs/api/v1/deep.md"),
        );
        assert_eq!(
            state_of(&indexing, "docs"),
            Some(IndexingDirectoryState::Indexing)
        );
        assert_eq!(
            state_of(&indexing, "notes"),
            Some(IndexingDirectoryState::Indexed)
        );

        let indexed = build(
            &["docs/top.md", "docs/api/v1/deep.md", "notes/done.md"],
            None,
        );
        assert_eq!(
            state_of(&indexed, "docs"),
            Some(IndexingDirectoryState::Indexed)
        );
    }

    #[test]
    fn opened_dirs_reads_each_open_value_decoded() {
        assert_eq!(opened_dirs(None), BTreeSet::new());
        assert_eq!(opened_dirs(Some("")), BTreeSet::new());
        assert_eq!(
            opened_dirs(Some("open=docs&t=1&open=docs%2Fapi+notes&open=docs")),
            BTreeSet::from(["docs".to_string(), "docs/api notes".to_string()])
        );
    }

    struct RouteTestApp {
        _cfg: TempDir,
        _root: TempDir,
        state: Arc<AppState>,
    }

    fn route_test_app() -> RouteTestApp {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let lib = chan_workspace::Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(root.path()).unwrap();
        let workspace = lib.open_workspace(root.path()).unwrap();
        workspace
            .write_text("archive/done.md", "# archived\n")
            .unwrap();
        workspace
            .write_bytes("archive/done.md.bak", b"# backup\n")
            .unwrap();
        workspace
            .write_text(
                "contacts/done.md",
                "---\nchan:\n  kind: contact\n---\n# Done\n",
            )
            .unwrap();
        workspace.write_text("notes/done.md", "# done\n").unwrap();
        workspace.write_text("notes/todo.md", "# todo\n").unwrap();
        workspace.index_file("contacts/done.md").unwrap();
        workspace.index_file("notes/done.md").unwrap();

        let state = Arc::new(AppState {
            token: Some("secret".to_string()),
            ..workspace_app_state(lib, root.path().to_path_buf(), workspace)
        });

        RouteTestApp {
            _cfg: cfg,
            _root: root,
            state,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn content_search_mode_resolution_does_not_starve_async_worker() {
        use std::sync::mpsc;
        use std::time::Duration;

        let app = route_test_app();
        let workspace = app
            .state
            .try_workspace()
            .expect("content search test workspace");
        let (resolver_started_tx, resolver_started_rx) = mpsc::channel();
        let (release_resolver_tx, release_resolver_rx) = mpsc::channel();
        let (timer_fired_tx, timer_fired_rx) = mpsc::channel();
        let coordinator = std::thread::spawn(move || {
            resolver_started_rx.recv().expect("resolver started");
            let starved = timer_fired_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err();
            release_resolver_tx.send(()).expect("release resolver");
            starved
        });
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = timer_fired_tx.send(());
        });

        let response = search_content_with_mode_resolver(
            workspace,
            ContentSearchParams {
                q: String::new(),
                limit: default_content_limit(),
                scope: None,
            },
            move |_| {
                resolver_started_tx.send(()).expect("signal resolver");
                release_resolver_rx.recv().expect("resolver release");
                Ok((SearchMode::Bm25, WorkspaceReadiness::default()))
            },
        )
        .await;
        timer.await.expect("timer task");

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !coordinator.join().expect("coordinator"),
            "filesystem-backed mode resolution starved the single async worker"
        );
    }

    #[tokio::test]
    async fn filename_recovery_matches_exact_basename_and_sorts_paths() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/search/files?q=done.md&limit=50")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let hits: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            hits.iter()
                .map(|hit| hit["path"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["archive/done.md", "notes/done.md"]
        );
    }

    #[tokio::test]
    async fn filename_recovery_loads_one_contact_path_set() {
        let app = route_test_app();
        let workspace = app
            .state
            .try_workspace()
            .expect("filename recovery test workspace");
        let mut contact_set_queries = 0;
        filename_recovery_with_contact_paths(&workspace, "recovery.md", 50, || {
            contact_set_queries += 1;
            Ok(BTreeSet::new())
        })
        .expect("instrumented recovery");

        assert_eq!(contact_set_queries, 1);
    }

    async fn spine_frames(app: &RouteTestApp, since: &str) -> Vec<serde_json::Value> {
        let request = Request::builder()
            .uri(format!("/api/indexing/state?stream=1&since={since}"))
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();
        let response = crate::router(app.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-ndjson"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let frames: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames[0]["type"], "meta");
        assert_eq!(frames.last().unwrap()["type"], "done", "{frames:?}");
        frames
    }

    fn spine_revision(frames: &[serde_json::Value]) -> &str {
        frames.last().unwrap()["revision"].as_str().unwrap()
    }

    fn spine_rows(
        frames: &[serde_json::Value],
    ) -> std::collections::BTreeMap<&str, &serde_json::Value> {
        let mut rows = std::collections::BTreeMap::new();
        for frame in &frames[1..frames.len() - 1] {
            assert_eq!(frame["type"], "nodes");
            let batch = frame["nodes"].as_array().unwrap();
            assert!(batch.len() <= 128);
            for node in batch {
                let path = node["path"].as_str().unwrap();
                if frames[0]["mode"] == "replace" && !path.is_empty() {
                    assert!(rows.contains_key(parent_dir(path)), "parent of {path}");
                }
                rows.insert(path, node);
            }
        }
        rows
    }

    #[tokio::test]
    async fn indexing_stream_delivers_deep_directories_then_only_changed_coverage() {
        use chan_workspace::workspace::listing_limit_test_hooks::{lower_tree_walk, walks_built};
        let app = route_test_app();
        let workspace = app.state.try_workspace().unwrap();
        workspace
            .write_text("notes/deep/files/item.txt", "hello")
            .unwrap();
        workspace.write_text("src/only.rs", "fn main() {}").unwrap();
        let _cap = lower_tree_walk(&workspace, 3);
        assert!(matches!(
            workspace.list_tree_filtered_unified(),
            Err(chan_workspace::ChanError::ListingTooLarge { .. })
        ));
        let before = walks_built(&workspace);
        let first = spine_frames(&app, "").await;
        assert_eq!(first[0]["mode"], "replace");
        assert_eq!(first[1]["nodes"][0]["path"], "");
        let first_tier = first
            .iter()
            .filter_map(|frame| frame["nodes"].as_array())
            .flatten()
            .map(|node| node["path"].as_str().unwrap())
            .take_while(|path| !path.contains('/'))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            first_tier,
            BTreeSet::from(["", "archive", "contacts", "notes", "src"])
        );
        let rows = spine_rows(&first);
        assert_eq!(rows["notes/deep/files"]["indexable_files"], 1);
        assert_eq!(rows["notes"]["indexable_files"], 3);
        assert_eq!(rows["notes"]["indexed_files"], 1);
        assert_eq!(rows["src"]["indexable_files"], 0);
        assert_eq!(rows["contacts"]["state"], "indexed");
        assert_eq!(rows[""]["indexed_files"], 2);
        assert_eq!(rows.len(), 7);
        let scanned = walks_built(&workspace);
        assert_eq!(scanned[""], before[""] + 1);

        let same = spine_frames(&app, spine_revision(&first)).await;
        assert_eq!(same[0]["mode"], "unchanged");
        assert_eq!(same.len(), 2);
        assert_eq!(spine_revision(&same), spine_revision(&first));
        workspace.index_file("notes/deep/files/item.txt").unwrap();
        let patch = spine_frames(&app, spine_revision(&first)).await;
        assert_eq!(patch[0]["mode"], "patch");
        let delta = spine_rows(&patch);
        assert_eq!(
            delta.keys().copied().collect::<Vec<_>>(),
            ["", "notes", "notes/deep", "notes/deep/files"]
        );
        assert_eq!(delta["notes/deep"]["state"], "indexed");
        assert_eq!(delta["notes"]["indexed_files"], 2);
        assert_eq!(delta[""]["indexed_files"], 3);
        assert_ne!(spine_revision(&patch), spine_revision(&first));
        let late = spine_frames(&app, spine_revision(&first)).await;
        assert_eq!(late[0]["mode"], "replace");
        assert_eq!(spine_rows(&late).len(), rows.len());
        assert_eq!(walks_built(&workspace), scanned);
    }

    #[tokio::test]
    async fn indexing_stream_invalidates_the_tree_for_scope_changes_and_directory_events() {
        use chan_workspace::{WatchEvent, WatchKind};
        let app = route_test_app();
        let workspace = app.state.try_workspace().unwrap();
        let first = spine_frames(&app, "").await;
        assert!(spine_rows(&first).contains_key("archive"));
        workspace
            .write_bytes(".gitignore", b"/contacts/\n")
            .unwrap();
        workspace
            .set_excluded_dirs(vec!["archive".to_owned()])
            .unwrap();
        let filtered = spine_frames(&app, spine_revision(&first)).await;
        assert_eq!(filtered[0]["mode"], "replace");
        let rows = spine_rows(&filtered);
        assert!(!rows.contains_key("archive"));
        assert!(!rows.contains_key("contacts"));
        workspace.write_bytes("media/day/img.png", b"raw").unwrap();
        let indexer = app.state.try_indexer().unwrap();
        app.state
            .index_events_tx
            .send(WatchEvent::dir(
                WatchKind::Created,
                "media",
                workspace.generation(),
            ))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while indexer.health_snapshot().last_event_at.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let added = spine_frames(&app, spine_revision(&filtered)).await;
        assert_eq!(added[0]["mode"], "replace");
        assert!(spine_rows(&added).contains_key("media/day"));
    }

    #[tokio::test]
    async fn indexing_stream_gzip_decodes_to_the_directory_frames() {
        use std::io::Read;
        let app = route_test_app();
        let request = Request::builder()
            .uri("/api/indexing/state?stream=1")
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let response = crate::router(app.state).oneshot(request).await.unwrap();
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut decoded = String::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .read_to_string(&mut decoded)
            .unwrap();
        let frames: Vec<serde_json::Value> = decoded
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames[0]["type"], "meta");
        assert_eq!(frames.last().unwrap()["type"], "done");
        assert_eq!(spine_rows(&frames).len(), 4);
    }

    #[test]
    fn indexing_directory_budget_does_not_count_files() {
        let files = (0..=fs_ops::LIST_TREE_LIMIT).map(|i| (format!("notes/{i}.rs"), false));
        let rows = crate::path_gate::indexer::spine::walk(
            vec!["notes".into()],
            files.chain([
                tree_entry("notes/deep", true),
                tree_entry("notes/deep/last.md", false),
            ]),
            &mut Default::default(),
            |_| Ok(()),
            || false,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].indexable_files, 1);
        assert_eq!(rows[2].path, "notes/deep");
    }

    #[tokio::test]
    async fn indexing_cancel_during_discovery_leaves_no_partial_cache() {
        let app = route_test_app();
        let (workspace, indexer) = app.state.try_workspace_and_indexer().unwrap();
        let scan = indexer.spine.acquire(true).await;
        let seen = std::cell::Cell::new(0);
        let result = scan.load(
            &workspace,
            None,
            |_| Ok(()),
            |_| {
                seen.set(seen.get() + 1);
                Ok(())
            },
            || seen.get() == 2,
        );
        assert!(matches!(result, Err(chan_workspace::ChanError::Cancelled)));
        assert_eq!(seen.get(), 2);
        assert!(matches!(
            workspace.indexed_path_set(|| true),
            Err(chan_workspace::ChanError::Cancelled)
        ));
        let full = spine_frames(&app, "").await;
        assert_eq!(spine_rows(&full).len(), 4);
        assert_eq!(
            full[1]["nodes"].as_array().unwrap().len(),
            1,
            "a fresh scan previews just the root first"
        );
    }

    #[tokio::test]
    async fn indexing_state_endpoint_requires_auth() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/indexing/state")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn indexing_state_endpoint_returns_dir_nodes() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/indexing/state")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["root"], "");
        assert_eq!(json["readiness"]["state"], "ready");
        let nodes = json["nodes"].as_array().unwrap();
        assert!(nodes.iter().any(|node| node["path"] == ""));
        assert!(nodes.iter().any(|node| node["path"] == "notes"));
        assert!(nodes.iter().all(|node| {
            matches!(
                node["state"].as_str(),
                Some("indexed" | "indexing" | "pending")
            )
        }));
        assert!(nodes.iter().all(|node| node["children_count"].is_u64()));
    }

    #[tokio::test]
    async fn indexing_state_endpoint_lists_the_levels_the_query_opens() {
        let app = route_test_app();
        app.state
            .try_workspace()
            .expect("indexing state test workspace")
            .write_text("notes/deep/inner/far.md", "# far\n")
            .unwrap();
        let router = crate::router(app.state);
        let paths = |query: &'static str| {
            let router = router.clone();
            async move {
                let request = Request::builder()
                    .uri(format!("/api/indexing/state{query}"))
                    .header(header::AUTHORIZATION, "Bearer secret")
                    .body(Body::empty())
                    .unwrap();
                let response = router.oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                json["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|node| node["path"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };

        assert_eq!(paths("").await, ["", "archive", "contacts", "notes"]);
        assert_eq!(
            paths("?open=notes").await,
            ["", "archive", "contacts", "notes", "notes/deep"]
        );
        assert_eq!(
            paths("?open=notes&open=notes%2Fdeep").await,
            [
                "",
                "archive",
                "contacts",
                "notes",
                "notes/deep",
                "notes/deep/inner"
            ]
        );
    }

    #[tokio::test]
    async fn index_status_preserves_its_tag_and_adds_recovery_readiness() {
        let app = route_test_app();
        app.state
            .try_workspace()
            .expect("index status test workspace")
            .request_recovery(chan_workspace::RecoveryAction::FullRebuild);
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/index/status")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["state"].is_string());
        assert!(json.get("status").is_none(), "status must stay flattened");
        assert_eq!(json["readiness"]["state"], "recovering");
        assert_eq!(json["readiness"]["required_action"], "full_rebuild");
    }

    #[tokio::test]
    async fn content_query_during_recovery_is_not_a_fresh_empty_result() {
        let app = route_test_app();
        app.state
            .try_workspace()
            .expect("content recovery test workspace")
            .request_recovery(chan_workspace::RecoveryAction::Reconcile);
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/search/content?q=done")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ready"], false);
        assert_eq!(json["readiness"]["state"], "recovering");
        assert_eq!(json["hits"], serde_json::json!([]));
    }

    #[test]
    fn legacy_search_mode_projects_the_core_decision() {
        assert_eq!(
            legacy_search_mode(EffectiveSearchMode::Hybrid),
            SearchMode::Hybrid
        );
        assert_eq!(
            legacy_search_mode(EffectiveSearchMode::Bm25),
            SearchMode::Bm25
        );
        assert_eq!(
            legacy_search_mode(EffectiveSearchMode::NotRun),
            SearchMode::Bm25
        );
    }

    #[tokio::test]
    async fn workspace_search_returns_the_core_result_shape() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .method("POST")
            .uri("/api/search/workspace")
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"domains":["file"]}"#))
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["workspace"]["root"].is_string());
        assert!(json["content_hits"].is_array());
        assert!(json["entity_matches"].is_array());
        assert!(json["nodes"].is_array());
        assert!(json["relationships"].is_array());
        assert!(json["errors"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn workspace_search_rejects_unknown_wire_enums_as_bad_request() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .method("POST")
            .uri("/api/search/workspace")
            .header(header::AUTHORIZATION, "Bearer secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"domains":["bogus"]}"#))
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// `route_test_app` builds a fresh workspace, so `semantic_enabled`
    /// defaults to false: the route must request (and report) bm25 for a
    /// real query regardless of whether a model is cached on the host.
    #[tokio::test]
    async fn content_search_reports_bm25_when_semantic_disabled() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/search/content?q=done")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["mode"], "bm25");
    }

    /// The empty-query short-circuit reports the same mode a real query
    /// would run, never a hardcoded one. With semantic disabled that is
    /// bm25, and the hit list stays empty.
    #[tokio::test]
    async fn content_search_empty_query_reports_flag_mode() {
        let app = route_test_app();
        let router = crate::router(app.state);
        let request = Request::builder()
            .uri("/api/search/content?q=")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();

        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["mode"], "bm25");
        assert_eq!(json["hits"].as_array().unwrap().len(), 0);
    }
}

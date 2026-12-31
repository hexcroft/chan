//! The workspace file routes' wire types and request plumbing, which the
//! standalone and transfer routes share, and the directory listing.
//!
//! What reads and changes workspace files lives in
//! [`crate::path_gate::http::files`]. A route whose row runs one typed operation
//! has its handler here: it takes the row's context and what the request
//! carries, binds the latter to the row's admit and hands the admit to the
//! tenant's operation. So have the read and the write of `/api/fs/{*path}`
//! and the upload to `/api/fs/upload`, whose rows have several arms: each
//! handler hands what its request carries to its row's resolver and runs
//! the arm the resolver picked, or answers what the resolver ran.

use std::{convert::Infallible, sync::Arc};

use axum::body::{Body, Bytes};
use axum::extract::{multipart::Field, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::error::{err, err_code, err_from, err_state, refused_read};
use crate::extract::{Json, Multipart, Path as AxumPath, Query};
use crate::path_gate::read::{ReadRefused, WorkspaceReadView};
use crate::path_gate::{
    endpoint, ConflictResolutionBody, DeleteFileQuery, GetFsPathArms, GetFsPathInput,
    PostFsUploadArms, PostFsUploadInput, PutFsPathArms, PutFsPathInput, ReadFileQuery, Row,
    TenantWorkspace, UploadRootQuery, WriteFileQuery,
};
use crate::routes::run_blocking;
use crate::self_writes::LiveAuthority;
use crate::state::AppState;

// The open route's tests hold a creation's plan with it.
#[cfg(test)]
pub(crate) use crate::path_gate::files::create_plan_hold;

/// File capability named by a workspace window. Omission on existing file
/// routes selects the user-root workspace capability.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FileRoot {
    Workspace,
    Draft,
    Filesystem,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct FileIdentity {
    pub(crate) root: FileRoot,
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) draft_id: Option<String>,
}

impl FileIdentity {
    pub(crate) fn draft(path: String, draft_id: String) -> Self {
        Self {
            root: FileRoot::Draft,
            path,
            draft_id: Some(draft_id),
        }
    }

    pub(crate) fn workspace(path: String) -> Self {
        Self {
            root: FileRoot::Workspace,
            path,
            draft_id: None,
        }
    }
}

/// Tree entry shape on the wire. Adds a `kind` discriminator on top
/// of chan-workspace's `TreeEntry` so the file browser, search overlay,
/// and graph inspector can render the right glyph + chip without a
/// per-file resolve round-trip. Six kinds (`document`, `contact`,
/// `text`, `media`, `binary`, `pending`) for regular files; absent on
/// directory entries (the frontend keys off `is_dir` for those).
///
/// Mapping (see `project_kind` below):
///   - `FileClass::EditableText` + contact frontmatter -> `contact`
///   - `FileClass::EditableText` + Markdown (`.md`)     -> `document`
///   - `FileClass::EditableText` non-Markdown (`.txt`)  -> `text`
///   - `FileClass::Text`                               -> `text`
///   - `FileClass::Image` / `FileClass::Pdf`           -> `media`
///   - `FileClass::Other` -> `pending`; a content sniff in
///     `list_files_sync` then resolves it to `text` (valid UTF-8, no
///     NUL) or `binary` for per-directory listings.
///
/// PDFs are media: the frontend's fullscreen viewer (state/pdfViewer.ts)
/// handles them via `<embed type="application/pdf">`. chan-workspace keeps
/// `FileClass::Pdf` as a distinct variant so a future iteration that
/// renders PDFs differently from images (per-page extract, OCR, ...)
/// can re-distinguish without revisiting the wire shape.
#[derive(Serialize)]
pub(crate) struct TreeEntryView {
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    pub(crate) mtime: Option<i64>,
    pub(crate) size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_class: Option<chan_workspace::PathClass>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<&'static str>,
}

/// Map a regular-file path (and its contact flag) to the wire kind
/// string. Returns `None` for directories so the existing serializer
/// drops the field on dir entries.
pub(crate) fn project_kind(path: &str, is_dir: bool, is_contact: bool) -> Option<&'static str> {
    if is_dir {
        return None;
    }
    if is_contact {
        return Some("contact");
    }
    Some(match chan_workspace::fs_ops::classify(path) {
        // Only Markdown (.md) is a graph "document" (graphed + wikilinked).
        // .txt stays editable + BM25-searchable but is not a document node,
        // so it rides the "text" wire kind alongside source/config text.
        // Keyed off `is_markdown_file` to stay in lockstep with the graph
        // ingest gate (`Workspace::rebuild_graph` / `index_file_inner`).
        chan_workspace::FileClass::EditableText
            if chan_workspace::fs_ops::is_markdown_file(path) =>
        {
            "document"
        }
        chan_workspace::FileClass::EditableText | chan_workspace::FileClass::Text => "text",
        chan_workspace::FileClass::Image | chan_workspace::FileClass::Pdf => "media",
        // Unknown extension/basename: the path alone can't tell text
        // from binary. Emit "pending" rather than prejudging "binary";
        // per-directory listings resolve it with a content sniff (see
        // `list_files_sync`), so the file browser still shows a final
        // "text"/"binary" kind. Only the recursive whole-tree listing
        // (image picker) leaves it "pending", and that caller reads
        // media kinds only.
        chan_workspace::FileClass::Other => "pending",
    })
}

#[derive(Deserialize)]
pub struct ListFilesQuery {
    /// Optional directory to list non-recursively. Missing preserves
    /// the legacy recursive listing for callers that still need a
    /// whole-workspace snapshot.
    #[serde(default)]
    pub(crate) dir: Option<String>,
}

pub async fn api_list_files(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListFilesQuery>,
) -> Response {
    let view = match state.workspace.read_view() {
        Ok(view) => view,
        Err(e) => return err_state(&e),
    };
    let result = run_blocking("list files", move || {
        list_files_sync(&state.workspace, &view, query)
    })
    .await;

    match result {
        Ok(Ok(out)) => Json(out).into_response(),
        Ok(Err(refused)) => refused_read(&refused),
        Err(failed) => failed.into_response(),
    }
}

pub(crate) fn list_files_sync(
    tenant: &TenantWorkspace,
    view: &WorkspaceReadView,
    query: ListFilesQuery,
) -> Result<Vec<TreeEntryView>, ReadRefused<chan_workspace::ChanError>> {
    // An open capability handle can outlive an unlinked root and read back as
    // an empty directory. Distinguish that terminal condition from a genuine
    // empty workspace so the File Browser renders an unavailable-root error.
    tenant.live_root(view)?;
    let tree = if let Some(dir) = query.dir.as_deref() {
        list_dir_entries(view, dir).map_err(ReadRefused::Failed)?
    } else {
        // The browser still reflects live disk, but it should not
        // recursively enumerate build/dependency trees that the workspace's
        // own indexing policy already treats as noise (`target/`,
        // `node_modules/`, ...). Repo roots can otherwise spend startup
        // walking hundreds of thousands of uninteresting files before the
        // user sees anything.
        //
        // An old `.Drafts/` in the user root lists like any other folder.
        // Sidecar drafts have a separate file root and stay out of this walk.
        view.list_tree_filtered()?
    };
    // Pull the contact-kind set in one shot; a single SQL scan beats N
    // per-path node_kind lookups on big workspaces.
    let contact_paths: std::collections::HashSet<String> = match view.contacts() {
        Ok(rows) => rows.into_iter().map(|c| c.rel_path).collect(),
        Err(_) => std::collections::HashSet::new(),
    };
    let classes = view
        .path_classes(tree.iter().map(|e| e.path.as_str()))
        .map_err(ReadRefused::Stale)?;
    let mut out: Vec<TreeEntryView> = tree
        .into_iter()
        .zip(classes)
        .map(|(e, class)| TreeEntryView {
            kind: project_kind(&e.path, e.is_dir, contact_paths.contains(&e.path)),
            path_class: listed_class(&e.path, class),
            path: e.path,
            is_dir: e.is_dir,
            mtime: e.mtime,
            size: e.size,
        })
        .collect();
    // Resolve the path-only "pending" kind with a bounded content
    // sniff, but only for per-directory listings (the file browser).
    // It lists one directory at a time, so this stays a handful of
    // 8 KiB reads per expand. The recursive whole-tree listing (no
    // `dir`, used by the image picker) is left untouched so we never
    // sniff the entire tree; its consumer reads media kinds only.
    if query.dir.is_some() {
        for entry in out.iter_mut() {
            if entry.kind == Some("pending") {
                entry.kind = Some(if view.sniff_is_text(&entry.path) {
                    "text"
                } else {
                    "binary"
                });
            }
        }
    }
    Ok(out)
}

/// A listed entry's class for the wire: none, with a warning, where it could
/// not be read.
fn listed_class(
    rel: &str,
    class: chan_workspace::Result<chan_workspace::PathClass>,
) -> Option<chan_workspace::PathClass> {
    match class {
        Ok(class) => Some(class),
        Err(e) => {
            tracing::warn!(%rel, ?e, "path classification failed");
            None
        }
    }
}

pub(crate) fn list_dir_entries(
    view: &WorkspaceReadView,
    dir: &str,
) -> chan_workspace::Result<Vec<chan_workspace::TreeEntry>> {
    let rel = normalize_dir_query(dir)?;
    let children = view.list(&rel)?;
    let mut out = Vec::with_capacity(children.len());
    for child in children {
        if child.is_dir && view.is_excluded_dir(&child.name) {
            continue;
        }
        let path = join_rel(&rel, &child.name);
        let stat = match view.stat(&path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%path, ?e, "list_dir_entries: stat failed; skipping");
                continue;
            }
        };
        out.push(chan_workspace::TreeEntry {
            path,
            is_dir: stat.is_dir,
            mtime: stat.mtime,
            size: if stat.is_dir { 0 } else { stat.size },
        });
    }
    Ok(out)
}

pub(crate) fn normalize_dir_query(dir: &str) -> chan_workspace::Result<String> {
    let trimmed = dir.trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    chan_workspace::fs_ops::validate_rel(trimmed)?;
    Ok(trimmed.to_string())
}

pub(crate) fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

#[derive(Serialize)]
pub(crate) struct FileResponse {
    pub(crate) path: String,
    pub(crate) content: String,
    pub(crate) mtime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mtime_ns: Option<String>,
    pub(crate) authority_version: Option<u64>,
    /// Document history in which the version counts. Absent for disk bytes
    /// without a matching clean checkpoint and for drawing sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) authority_epoch: Option<String>,
    pub(crate) disk_conflicted: bool,
    /// While `disk_conflicted`, the disk side of the session's conflict: the
    /// file's time as a decimal string, or null where that side is a gone
    /// file. Absent otherwise. An overwrite names it back as
    /// `disk_mtime_ns`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conflict_disk_mtime_ns: Option<Option<String>>,
    /// While `disk_conflicted`, the name of that disk side: an opaque string
    /// that moves whenever the side's bytes or its time do, so it tells
    /// apart two sides at one time. Absent otherwise. An overwrite names it
    /// back as `disk_side`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conflict_disk_side: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_class: Option<chan_workspace::PathClass>,
    /// Workspace reads check the target and parent permissions without
    /// creating anything. The write still performs its own preflight.
    pub(crate) writable: bool,
    /// One server-owned threshold shared by buffered editor reads and the
    /// incremental indexer. The chunked read still reports it so clients can
    /// explain why an oversized file remains streamable but is not indexed.
    pub(crate) max_editable_bytes: u64,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum FileStreamEvent<'a> {
    Meta {
        path: &'a str,
        size: u64,
        mtime: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mtime_ns: Option<String>,
        authority_version: Option<u64>,
        /// As [`FileResponse::authority_epoch`].
        #[serde(skip_serializing_if = "Option::is_none")]
        authority_epoch: Option<&'a str>,
        disk_conflicted: bool,
        /// As [`FileResponse::conflict_disk_mtime_ns`].
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_mtime_ns: Option<Option<String>>,
        /// As [`FileResponse::conflict_disk_side`].
        #[serde(skip_serializing_if = "Option::is_none")]
        conflict_disk_side: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        path_class: Option<chan_workspace::PathClass>,
        writable: bool,
        max_editable_bytes: u64,
    },
    Chunk {
        content: &'a str,
        bytes: usize,
    },
    Done,
    Error {
        error: String,
    },
}

pub(crate) enum FileStreamMessage {
    Data(Bytes),
    Error(chan_workspace::ChanError),
}

pub(crate) fn ndjson_bytes(event: &FileStreamEvent<'_>) -> Result<Bytes, serde_json::Error> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    Ok(Bytes::from(line))
}

pub(crate) fn ndjson_error_bytes(error: String) -> Bytes {
    match ndjson_bytes(&FileStreamEvent::Error { error }) {
        Ok(bytes) => bytes,
        Err(e) => Bytes::from(format!(
            "{{\"type\":\"error\",\"error\":\"failed to encode stream error: {e}\"}}\n"
        )),
    }
}

pub(crate) fn download_filename(path: &str) -> String {
    let raw = path
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("download");
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '"' || ch == ':' || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    if out.trim().is_empty() || out == "." || out == ".." {
        "download".to_string()
    } else {
        out
    }
}

#[test]
fn download_names_fall_back_for_dot_components() {
    for path in [".", "..", "folder/.", r"folder\.."] {
        assert_eq!(download_filename(path), "download", "{path}");
        assert_eq!(download_archive_filename(path), "download.tar", "{path}");
    }
    assert_eq!(download_filename(".profile"), ".profile");
}

pub(crate) fn content_disposition_attachment(path: &str) -> String {
    format!("attachment; filename=\"{}\"", download_filename(path))
}

fn download_archive_filename(path: &str) -> String {
    let name = download_filename(path);
    if name.to_ascii_lowercase().ends_with(".tar") {
        name
    } else {
        format!("{name}.tar")
    }
}

pub(crate) fn content_disposition_archive(path: &str) -> String {
    format!(
        "attachment; filename=\"{}\"",
        download_archive_filename(path)
    )
}

/// Outcome of resolving a request's `Range` header against a file's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeOutcome {
    /// No header, a non-`bytes` unit, a syntactically invalid value, or
    /// a multi-range request: serve the complete file as a plain 200.
    /// RFC 9110 requires ignoring invalid `Range` headers and allows
    /// answering any `Range` with the full representation.
    Full,
    /// One satisfiable byte range, resolved to a concrete window.
    Slice { start: u64, len: u64 },
    /// A syntactically valid range no byte of the file satisfies: 416.
    Unsatisfiable,
}

/// Resolve a `Range` header value against `size`. Single-range
/// `bytes=` forms only (`A-B`, `A-`, `-N`); anything else degrades to
/// `Full`, never to an error, because a range-blind response is always
/// a correct one.
pub(crate) fn resolve_range(header: Option<&str>, size: u64) -> RangeOutcome {
    let Some(value) = header else {
        return RangeOutcome::Full;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((start_text, end_text)) = spec.split_once('-') else {
        return RangeOutcome::Full;
    };
    if start_text.is_empty() {
        // Suffix form `-N`: the final N bytes. `-0` is well-formed but
        // matches nothing, as does any suffix of an empty file.
        let Ok(suffix) = end_text.parse::<u64>() else {
            return RangeOutcome::Full;
        };
        if suffix == 0 || size == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return RangeOutcome::Slice {
            start,
            len: size - start,
        };
    }
    let Ok(start) = start_text.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if start >= size {
        return RangeOutcome::Unsatisfiable;
    }
    if end_text.is_empty() {
        // Open form `A-`: from A to EOF.
        return RangeOutcome::Slice {
            start,
            len: size - start,
        };
    }
    let Ok(end) = end_text.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if end < start {
        return RangeOutcome::Full;
    }
    RangeOutcome::Slice {
        start,
        len: end.min(size - 1) - start + 1,
    }
}

pub(crate) fn query_flag(value: &Option<String>) -> bool {
    matches!(
        value.as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON")
    )
}

/// The one spelling of a workspace path that the document and drawing
/// registries and the path locks key on: the path as the workspace resolves
/// it, with no leading slash and no empty or `.` segment. A route turns the
/// path it was given into this once, before it consults any of them, so
/// `./a.md`, `/a.md` and `notes//a.md` meet the session the file has.
pub(crate) fn session_path(raw: &str) -> chan_workspace::Result<String> {
    Ok(chan_workspace::fs_ops::rel_path_text(
        &chan_workspace::fs_ops::validate_rel(raw)?,
    ))
}

pub(crate) fn is_active_content_path(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("svg" | "svgz" | "html" | "htm" | "xhtml" | "xml" | "pdf")
    )
}

#[derive(Serialize)]
pub(crate) struct WriteResponse {
    /// Mtime after the write. Frontend stores this as the next
    /// CAS token for subsequent saves so the client and disk stay
    /// in lock-step without an extra stat round-trip.
    pub(crate) mtime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mtime_ns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) authority_version: Option<u64>,
    /// As [`FileResponse::authority_epoch`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) authority_epoch: Option<String>,
    pub(crate) disk_conflicted: bool,
}

#[derive(Serialize)]
struct WriteConflictBody {
    /// Mtime currently on disk, returned so the client knows what
    /// token to use on a follow-up "overwrite" attempt without a
    /// separate stat call. None when the file disappeared between
    /// the client's last fetch and now (rare; treat as "create
    /// fresh" on the retry).
    current_mtime: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_mtime_ns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_authority_version: Option<u64>,
    /// The id of the document session object that refused the write, for
    /// the retry to name beside `current_authority_version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    current_authority_epoch: Option<String>,
    disk_conflicted: bool,
    /// Where the write met the conflict a session holds with the disk, that
    /// conflict's disk side: the file's time as a decimal string, or null
    /// where that side is a gone file. Absent otherwise. As a read's field
    /// of the same name; `current_mtime_ns` falls back to the session's
    /// token where that side is a gone file, so a page names this one back
    /// to an overwrite.
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict_disk_mtime_ns: Option<Option<String>>,
    /// Beside `conflict_disk_mtime_ns`, the name of that disk side, as a
    /// read's field of the same name.
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict_disk_side: Option<String>,
}

/// The write conflict's answer. `authority` is the live authority that
/// refused the write, absent on the disk path.
pub(crate) fn write_precondition_response(
    status: StatusCode,
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    disk_conflicted: bool,
) -> Response {
    write_refusal(status, current_mtime_ns, authority, disk_conflicted, None)
}

/// [`write_precondition_response`], naming the disk side of the conflict a
/// session holds where the write met one: its time
/// (`conflict_disk_mtime_ns`) and its name (`conflict_disk_side`).
pub(crate) fn write_refusal(
    status: StatusCode,
    current_mtime_ns: Option<i64>,
    authority: Option<LiveAuthority<'_>>,
    disk_conflicted: bool,
    conflict_side: Option<(Option<i64>, Option<String>)>,
) -> Response {
    let message = if status == StatusCode::PRECONDITION_REQUIRED {
        "a changed write must echo the authority version it last read"
    } else {
        "file changed on disk since it was read"
    };
    err_code(
        status,
        message.into(),
        "write_conflict",
        WriteConflictBody {
            current_mtime: current_mtime_ns.map(|ns| ns / 1_000_000_000),
            current_mtime_ns: current_mtime_ns.map(|ns| ns.to_string()),
            current_authority_version: authority.map(|authority| authority.version),
            current_authority_epoch: authority
                .and_then(|authority| authority.epoch)
                .map(str::to_string),
            disk_conflicted,
            conflict_disk_mtime_ns: conflict_side
                .as_ref()
                .map(|(time, _)| time.map(|ns| ns.to_string())),
            conflict_disk_side: conflict_side.and_then(|(_, name)| name),
        },
    )
}

pub(crate) enum RequestBodyMessage {
    Chunk(Bytes),
    Complete,
    Failed(String),
}

pub(crate) async fn feed_request_body(body: Body, tx: mpsc::Sender<RequestBodyMessage>) {
    let mut stream = body.into_data_stream();
    while let Some(next) = stream.next().await {
        let message = match next {
            Ok(bytes) => RequestBodyMessage::Chunk(bytes),
            Err(error) => RequestBodyMessage::Failed(error.to_string()),
        };
        let terminal = matches!(message, RequestBodyMessage::Failed(_));
        if tx.send(message).await.is_err() || terminal {
            return;
        }
    }
    let _ = tx.send(RequestBodyMessage::Complete).await;
}

pub(crate) async fn feed_body_until_consumed<T>(
    body: Body,
    tx: mpsc::Sender<RequestBodyMessage>,
    consumer: tokio::task::JoinHandle<T>,
) -> Result<T, tokio::task::JoinError> {
    feed_until_consumed(feed_request_body(body, tx), consumer).await
}

/// Drive `feed` while `consumer` takes what it sends, and answer the
/// consumer's end.
async fn feed_until_consumed<T>(
    feed: impl std::future::Future<Output = ()>,
    mut consumer: tokio::task::JoinHandle<T>,
) -> Result<T, tokio::task::JoinError> {
    tokio::pin!(feed);
    // A consumer can refuse while the body stays silent. A completed feed
    // still waits for the consumer to finish or discard its atomic write.
    tokio::select! {
        result = &mut consumer => result,
        () = &mut feed => consumer.await,
    }
}

pub(crate) fn stalled_body(
    destination: &str,
    received: u64,
    bound: std::time::Duration,
) -> chan_workspace::ChanError {
    chan_workspace::ChanError::BodyStalled {
        destination: destination.to_owned(),
        detail: format!("stalled after {received} bytes with no progress for {bound:?}"),
    }
}

/// Uploads and raw writes share the tenant's no-progress policy.
pub(crate) fn consume_transfer_body(
    rx: &mut mpsc::Receiver<RequestBodyMessage>,
    cancel: &crate::bulk_transfer::BulkCancel,
    destination: &str,
    write_chunk: impl FnMut(&[u8]) -> chan_workspace::Result<()>,
) -> chan_workspace::Result<()> {
    let mut received = 0u64;
    consume_body_with(
        || {
            let message = cancel.recv(rx).map_err(|error| {
                if cancel.is_stalled() {
                    stalled_body(destination, received, cancel.stall_timeout())
                } else {
                    chan_workspace::ChanError::from(error)
                }
            })?;
            if let Some(RequestBodyMessage::Chunk(bytes)) = &message {
                received = received.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            }
            Ok(message)
        },
        write_chunk,
    )
}

pub(crate) fn incomplete_body(error: String) -> chan_workspace::ChanError {
    chan_workspace::ChanError::IncompleteBody(format!("read failed: {error}"))
}

fn consume_body_with(
    mut receive: impl FnMut() -> chan_workspace::Result<Option<RequestBodyMessage>>,
    mut write_chunk: impl FnMut(&[u8]) -> chan_workspace::Result<()>,
) -> chan_workspace::Result<()> {
    while let Some(bytes) = body_chunk(receive()?)? {
        write_chunk(&bytes)?;
    }
    Ok(())
}

/// What a body's consumer makes of the next message of its feed: a chunk,
/// or none at the body's end. A body that failed, or whose feed ended
/// before its end, is the error the consumer answers.
fn body_chunk(message: Option<RequestBodyMessage>) -> chan_workspace::Result<Option<Bytes>> {
    match message {
        Some(RequestBodyMessage::Chunk(bytes)) => Ok(Some(bytes)),
        Some(RequestBodyMessage::Complete) => Ok(None),
        Some(RequestBodyMessage::Failed(error)) => Err(incomplete_body(error)),
        // The sender is gone without a terminal message only when the
        // request ended without its body.
        None => Err(chan_workspace::ChanError::IncompleteBody(
            "ended before completion".into(),
        )),
    }
}

struct TextAccumulator {
    text: String,
    utf8_tail: Vec<u8>,
    written: u64,
    limit: u64,
}

impl TextAccumulator {
    fn new(limit: u64) -> Self {
        Self {
            text: String::new(),
            utf8_tail: Vec::with_capacity(4),
            written: 0,
            limit,
        }
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> chan_workspace::Result<()> {
        let attempted = self
            .written
            .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if attempted > self.limit {
            return Err(chan_workspace::ChanError::WriteTooLarge {
                kind: "text",
                size: attempted,
                limit: self.limit,
            });
        }
        let mut offset = 0usize;
        if !self.utf8_tail.is_empty() {
            let needed = utf8_width(self.utf8_tail[0])
                .ok_or_else(invalid_request_utf8)?
                .saturating_sub(self.utf8_tail.len());
            if chunk.len() < needed {
                self.utf8_tail.extend_from_slice(chunk);
                self.written = attempted;
                return Ok(());
            }
            self.utf8_tail.extend_from_slice(&chunk[..needed]);
            let text = std::str::from_utf8(&self.utf8_tail).map_err(|_| invalid_request_utf8())?;
            self.text.push_str(text);
            self.utf8_tail.clear();
            offset = needed;
        }
        match std::str::from_utf8(&chunk[offset..]) {
            Ok(text) => self.text.push_str(text),
            Err(error) if error.error_len().is_none() => {
                let valid = &chunk[offset..offset + error.valid_up_to()];
                self.text
                    .push_str(std::str::from_utf8(valid).expect("valid_up_to is valid UTF-8"));
                self.utf8_tail
                    .extend_from_slice(&chunk[offset + error.valid_up_to()..]);
            }
            Err(_) => return Err(invalid_request_utf8()),
        }
        self.written = attempted;
        Ok(())
    }

    fn finish(self) -> chan_workspace::Result<String> {
        if self.utf8_tail.is_empty() {
            Ok(self.text)
        } else {
            Err(invalid_request_utf8())
        }
    }
}

fn utf8_width(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

fn invalid_request_utf8() -> chan_workspace::ChanError {
    chan_workspace::ChanError::Io("raw text write body is not valid UTF-8".into())
}

pub(crate) async fn read_multipart_text_field(
    field: Field<'_>,
    stall: &crate::bulk_transfer::BulkCancel,
    label: &str,
    control: Option<&crate::routes::transfer::UploadControl>,
) -> chan_workspace::Result<String> {
    const METADATA_LIMIT: u64 = 64 * 1024;
    let mut accumulator = TextAccumulator::new(METADATA_LIMIT);
    consume_multipart_field(field, stall, label, control, |bytes| {
        accumulator.write_chunk(bytes)
    })
    .await?;
    accumulator.finish()
}

async fn cancelled_or_pending(control: Option<&crate::routes::transfer::UploadControl>) {
    match control {
        Some(control) => control.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn await_multipart<T>(
    read: impl std::future::Future<Output = T>,
    deadline: std::pin::Pin<&mut tokio::time::Sleep>,
    stall: &crate::bulk_transfer::BulkCancel,
    label: &str,
    received: u64,
    control: Option<&crate::routes::transfer::UploadControl>,
) -> chan_workspace::Result<T> {
    // A requested cancel wins even when data and the timer are both ready;
    // otherwise available data is progress, including at the deadline.
    tokio::select! {
        biased;
        () = cancelled_or_pending(control) => Err(crate::routes::transfer::client_cancelled_body()),
        result = read => Ok(result),
        () = deadline => Err(stalled_body(label, received, stall.stall_timeout())),
    }
}

async fn consume_multipart_field(
    mut field: Field<'_>,
    stall: &crate::bulk_transfer::BulkCancel,
    label: &str,
    control: Option<&crate::routes::transfer::UploadControl>,
    mut consume: impl FnMut(&[u8]) -> chan_workspace::Result<()>,
) -> chan_workspace::Result<u64> {
    let bound = stall.stall_timeout();
    let deadline = tokio::time::sleep(bound);
    tokio::pin!(deadline);
    let mut received = 0u64;
    while let Some(bytes) = await_multipart(
        field.chunk(),
        deadline.as_mut(),
        stall,
        label,
        received,
        control,
    )
    .await?
    .map_err(|error| chan_workspace::ChanError::Io(error.to_string()))?
    {
        consume(&bytes)?;
        if !bytes.is_empty() {
            received = received.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
            deadline.as_mut().reset(tokio::time::Instant::now() + bound);
        }
    }
    Ok(received)
}

fn multipart_read_error(error: &chan_workspace::ChanError) -> Response {
    match error {
        chan_workspace::ChanError::BodyStalled { .. }
        | chan_workspace::ChanError::IncompleteBody(_) => err_from(error),
        _ => err(StatusCode::BAD_REQUEST, format!("multipart read: {error}")),
    }
}

/// Read a classic write's body whole, as text within `limit`: the write a
/// live session takes, and the standalone window's. It is read on a task
/// of its own and never on a thread of the blocking pool, since the text
/// it accumulates asks nothing of the filesystem and the client sets the
/// body's pace. The body's no-progress bound is `cancel`'s stall bound,
/// counted on the runtime's clock from its last chunk: a body silent for
/// it is [`chan_workspace::ChanError::BodyStalled`], naming the bytes it
/// had. A body past `limit` is refused as it arrives, and one that is not
/// UTF-8, that failed or that ended before its end is refused once that is
/// known.
pub(crate) async fn accumulate_text_body(
    body: Body,
    limit: u64,
    destination: String,
    cancel: crate::bulk_transfer::BulkCancel,
) -> chan_workspace::Result<String> {
    let (tx, mut rx) = mpsc::channel(8);
    let consumer = tokio::spawn(async move {
        let bound = cancel.stall_timeout();
        let deadline = tokio::time::sleep(bound);
        tokio::pin!(deadline);
        let mut accumulator = TextAccumulator::new(limit);
        let mut received = 0u64;
        loop {
            // A chunk that is there is progress, even at the deadline.
            let message = tokio::select! {
                biased;
                message = rx.recv() => message,
                () = &mut deadline => return Err(stalled_body(&destination, received, bound)),
            };
            let Some(chunk) = body_chunk(message)? else {
                return accumulator.finish();
            };
            accumulator.write_chunk(&chunk)?;
            received = received.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            deadline.as_mut().reset(tokio::time::Instant::now() + bound);
        }
    });
    feed_body_until_consumed(body, tx, consumer)
        .await
        .map_err(|error| chan_workspace::ChanError::Io(error.to_string()))?
}

pub(crate) fn parse_optional_mtime_ns(value: Option<&str>) -> Result<Option<i64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() {
        return Err("expected_mtime_ns must be a decimal nanosecond timestamp".into());
    }
    value
        .parse::<i64>()
        .map(Some)
        .map_err(|_| "expected_mtime_ns must be a decimal nanosecond timestamp".into())
}

/// Window identity carried by workspace mutations that change tree entries.
#[derive(Default, Deserialize)]
pub(crate) struct MutationWindowQuery {
    pub(crate) w: Option<String>,
    pub(crate) root: Option<FileRoot>,
    pub(crate) draft_id: Option<String>,
}

pub(crate) fn window_from_query(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|w| !w.is_empty() && w.len() <= 256)
}

impl MutationWindowQuery {
    pub(crate) fn window(&self) -> Option<&str> {
        window_from_query(self.w.as_deref())
    }

    pub(crate) fn refuses_workspace_identity(&self) -> bool {
        refuses_workspace_identity(self.root, self.draft_id.as_deref())
    }
}

#[derive(Default, Deserialize)]
pub(crate) struct WorkspaceMutationTag {
    root: Option<FileRoot>,
    draft_id: Option<String>,
}

impl WorkspaceMutationTag {
    pub(crate) fn refuses_workspace_identity(&self) -> bool {
        refuses_workspace_identity(self.root, self.draft_id.as_deref())
    }
}

fn refuses_workspace_identity(root: Option<FileRoot>, draft_id: Option<&str>) -> bool {
    root.is_some_and(|root| root != FileRoot::Workspace) || draft_id.is_some()
}

pub(crate) fn workspace_post_tag_refusal() -> Response {
    err(
        StatusCode::BAD_REQUEST,
        "draft and filesystem identities cannot be used through this workspace mutation".into(),
    )
}

#[derive(Deserialize)]
pub struct CreateBody {
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    /// Optional initial contents for files. Ignored for directories.
    pub(crate) content: Option<String>,
    #[serde(flatten)]
    pub(crate) tag: WorkspaceMutationTag,
}

#[derive(Debug, Serialize)]
pub(crate) struct UploadFileResponse {
    pub(crate) path: String,
    pub(crate) size: u64,
}

/// Where one upload lands, as the multipart parts named it and before the
/// target is resolved. Grouped so the admitted path stays inside clippy's
/// argument budget without an allow.
pub(crate) struct UploadDestination {
    pub(crate) dir: String,
    pub(crate) replace_path: Option<String>,
    pub(crate) filename: String,
}

impl UploadDestination {
    /// The path the upload asked for, for a log line: the path it replaces,
    /// or its file name under its directory.
    pub(crate) fn label(&self) -> String {
        match &self.replace_path {
            Some(path) => path.clone(),
            None if self.dir.is_empty() => self.filename.clone(),
            None => format!("{}/{}", self.dir.trim_end_matches('/'), self.filename),
        }
    }
}

/// Which multipart parts may name an upload's destination. A `file` part
/// that arrives before one of them is refused with a message naming exactly
/// these parts, so the choice carries its own refusal text.
#[derive(Clone, Copy)]
pub(crate) enum UploadDestinationParts {
    /// `dir` creates under a directory and `path` replaces a file: the
    /// workspace and Files lanes.
    DirOrPath,
    /// `dir` alone: the terminal lane targets a directory and has no replace
    /// flow, so a `path` part is not a destination. Counting it would admit a
    /// body with no `dir`, and an empty `dir` resolves to the filesystem root
    /// on that lane.
    DirOnly,
}

impl UploadDestinationParts {
    fn accepts_path(self) -> bool {
        matches!(self, Self::DirOrPath)
    }

    fn file_first_refusal(self) -> &'static str {
        match self {
            Self::DirOrPath => "`dir` or `path` must precede the streaming `file` part",
            Self::DirOnly => "`dir` must precede the streaming `file` part",
        }
    }
}

/// The multipart prologue every streaming upload route runs: the destination
/// parts are read until the `file` part arrives, and `then` receives that
/// part still live, so the lane consumes it chunk by chunk. The file part is
/// handed to a continuation rather than returned: a field returned from
/// inside the loop would tie every `next_field` borrow to the caller's
/// lifetime, which the borrow checker refuses (E0499) even though the early
/// return never polls the multipart again.
///
/// Nothing is admitted or written before the file part. Metadata errors
/// answer 400; silence answers 408 under the tenant's stall bound. Ignored
/// parts are drained without accumulating, under the same chunk bound as
/// text fields. Each boundary/header transition has one parser deadline.
pub(crate) async fn with_upload_destination<F>(
    multipart: &mut Multipart,
    accepted: UploadDestinationParts,
    stall: &crate::bulk_transfer::BulkCancel,
    control: Option<&crate::routes::transfer::UploadControl>,
    then: F,
) -> Response
where
    F: for<'f> AsyncFnOnce(UploadDestination, Field<'f>) -> Response,
{
    with_upload_destination_checked(multipart, accepted, false, stall, control, then).await
}

pub(crate) async fn with_upload_destination_checked<F>(
    multipart: &mut Multipart,
    accepted: UploadDestinationParts,
    refuse_identity_parts: bool,
    stall: &crate::bulk_transfer::BulkCancel,
    control: Option<&crate::routes::transfer::UploadControl>,
    then: F,
) -> Response
where
    F: for<'f> AsyncFnOnce(UploadDestination, Field<'f>) -> Response,
{
    let mut dir = String::new();
    let mut replace_path: Option<String> = None;
    let mut destination_seen = false;
    let mut received = 0u64;
    loop {
        let deadline = tokio::time::sleep(stall.stall_timeout());
        tokio::pin!(deadline);
        let next = match await_multipart(
            multipart.next_field(),
            deadline.as_mut(),
            stall,
            "multipart part header",
            received,
            control,
        )
        .await
        {
            Ok(next) => next,
            Err(error) => return err_from(&error),
        };
        match next {
            Ok(Some(field)) => {
                let name = field.name().unwrap_or("").to_owned();
                match name.as_str() {
                    "root" | "draft_id" if refuse_identity_parts => {
                        return workspace_post_tag_refusal();
                    }
                    "file" => {
                        if !destination_seen {
                            return err(
                                StatusCode::BAD_REQUEST,
                                accepted.file_first_refusal().into(),
                            );
                        }
                        let filename = field.file_name().unwrap_or("").to_owned();
                        return then(
                            UploadDestination {
                                dir,
                                replace_path,
                                filename,
                            },
                            field,
                        )
                        .await;
                    }
                    "dir" => {
                        match read_multipart_text_field(field, stall, "multipart dir", control)
                            .await
                        {
                            Ok(s) => {
                                received = received
                                    .saturating_add(u64::try_from(s.len()).unwrap_or(u64::MAX));
                                dir = s;
                                destination_seen = true;
                            }
                            Err(e) => {
                                return multipart_read_error(&e);
                            }
                        }
                    }
                    "path" if accepted.accepts_path() => {
                        match read_multipart_text_field(field, stall, "multipart path", control)
                            .await
                        {
                            Ok(s) => {
                                received = received
                                    .saturating_add(u64::try_from(s.len()).unwrap_or(u64::MAX));
                                replace_path = Some(s);
                                destination_seen = true;
                            }
                            Err(e) => {
                                return multipart_read_error(&e);
                            }
                        }
                    }
                    _ => match consume_multipart_field(
                        field,
                        stall,
                        "multipart ignored part",
                        control,
                        |_| Ok(()),
                    )
                    .await
                    {
                        Ok(bytes) => received = received.saturating_add(bytes),
                        Err(chan_workspace::ChanError::Io(error)) => {
                            return err(
                                StatusCode::BAD_REQUEST,
                                format!("multipart parse: {error}"),
                            );
                        }
                        Err(error) => return err_from(&error),
                    },
                }
            }
            Ok(None) => break,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("multipart parse: {e}")),
        }
    }

    err(
        StatusCode::BAD_REQUEST,
        "missing `file` part in multipart body".into(),
    )
}

/// Admit one upload and write it inside a SINGLE lane job.
///
/// The job is the writer. It is admitted before the first body byte is
/// pulled, so a refusal has read nothing, opened nothing and left no temp
/// file, and the disk work runs on the transfer lane rather than the pool
/// that serves editor saves and terminal spawns. The async half only moves
/// the multipart field into the job's bounded channel; that channel is also
/// the backpressure, so a queued upload stalls its sender instead of
/// buffering the body. Returning early drops the job, which cancels it and
/// releases its slot.
///
/// `write` is the lane's writer, run on the lane with the job's cancellation
/// signal and the channel's receiving end. `map_err` renders its error, so a
/// lane with structured refusals of its own keeps them, and may name what
/// the lane resolved before admission. `destination` names the upload in the
/// line a stall logs.
pub(crate) async fn stream_upload_tracked<T, W, M>(
    bulk: &crate::bulk_transfer::BulkTransferTenant,
    events: Option<tokio::sync::broadcast::Sender<String>>,
    tracking: Option<crate::routes::transfer::TransferTracking>,
    field: Field<'_>,
    destination: String,
    write: W,
    map_err: M,
) -> Response
where
    T: Serialize + Send + 'static,
    W: FnOnce(
            &crate::bulk_transfer::BulkCancel,
            mpsc::Receiver<RequestBodyMessage>,
        ) -> chan_workspace::Result<T>
        + Send
        + 'static,
    M: Fn(&chan_workspace::ChanError) -> Response,
{
    let fed = feed_upload(events, tracking, field, &map_err, |rx, control| {
        let writer = move |cancel: &crate::bulk_transfer::BulkCancel| write(cancel, rx);
        match control {
            Some(control) => control.submit(bulk, writer, &map_err),
            None => bulk
                .submit(writer)
                .map_err(|error| Box::new(error.into_response())),
        }
    })
    .await;
    let FedUpload {
        admission: _admission,
        outcome,
        forwarded,
    } = match fed {
        Ok(fed) => fed,
        Err(response) => return response,
    };
    render_upload(outcome, map_err, || {
        stalled_body(&destination, forwarded, bulk.stall_timeout())
    })
}

/// What keeps an admitted upload's transfer metric and queue reporter alive,
/// with its job's handle. A lane that runs its job in phases holds it
/// through the last, so neither ends before the upload is answered.
pub(crate) struct UploadAdmission<X> {
    pub(crate) job: crate::bulk_transfer::BulkJob<X>,
    _metrics: chan_metrics::Guard<'static>,
    _alive: tokio::sync::oneshot::Sender<Infallible>,
}

/// An admitted upload whose body was fed to its job until the job answered.
struct FedUpload<X> {
    admission: UploadAdmission<X>,
    outcome: crate::bulk_transfer::BulkOutcome<X>,
    /// The bytes handed to the job, for the words that report a stall.
    forwarded: u64,
}

/// An admitted upload ([`admit_upload_job`]), with the upload's cancel
/// control, when the client sent one.
type AdmittedUpload<X> = (
    UploadAdmission<X>,
    Option<Arc<crate::routes::transfer::UploadControl>>,
);

/// The admission every streaming upload lane shares: `admit` submits the
/// lane's job (with the upload's cancel control, when the client sent one),
/// and the upload's transfer metric and queue reporter start with it.
/// Answers the admission and that control, which the upload's feed watches
/// ([`upload_feed`]); `Err` is the answer to a refusal at admission, boxed as
/// `admit` boxes it.
pub(crate) fn admit_upload_job<X>(
    events: Option<tokio::sync::broadcast::Sender<String>>,
    tracking: Option<crate::routes::transfer::TransferTracking>,
    admit: impl FnOnce(
        Option<&crate::routes::transfer::UploadControl>,
    ) -> Result<crate::bulk_transfer::BulkJob<X>, Box<Response>>,
) -> Result<AdmittedUpload<X>, Box<Response>> {
    let control = tracking
        .as_ref()
        .and_then(|tracking| tracking.upload.clone());
    let job = admit(control.as_deref())?;
    let metrics = chan_metrics::TRANSFERS.enter();
    let (alive, alive_rx) = tokio::sync::oneshot::channel::<Infallible>();
    if let (Some(events), Some(tracking)) = (events, tracking) {
        crate::routes::ws::spawn_transfer_queue_reporter(
            events,
            tracking.window_id,
            tracking.transfer_id,
            job.tracker(),
            alive_rx,
        );
    }
    let admission = UploadAdmission {
        job,
        _metrics: metrics,
        _alive: alive,
    };
    Ok((admission, control))
}

/// The feed every streaming upload lane shares: the multipart field is
/// moved into `tx`, the body's channel, chunk by chunk, each counted in
/// `forwarded` once sent, until the body ends, the channel's receiving end
/// is gone or the client's cancel `control` fires. Answers the body's
/// failure, where it failed.
pub(crate) async fn upload_feed(
    mut field: Field<'_>,
    tx: mpsc::Sender<RequestBodyMessage>,
    control: Option<Arc<crate::routes::transfer::UploadControl>>,
    forwarded: &std::sync::atomic::AtomicU64,
) -> Option<String> {
    loop {
        let next = tokio::select! {
            next = field.chunk() => next,
            () = cancelled_or_pending(control.as_deref()) => return None,
        };
        let message = match next {
            Ok(Some(bytes)) => {
                chan_metrics::TRANSFERS.received(bytes.len());
                RequestBodyMessage::Chunk(bytes)
            }
            Ok(None) => RequestBodyMessage::Complete,
            Err(error) => RequestBodyMessage::Failed(error.to_string()),
        };
        let failure = match &message {
            RequestBodyMessage::Failed(error) => Some(error.clone()),
            _ => None,
        };
        let length = match &message {
            RequestBodyMessage::Chunk(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            _ => 0,
        };
        let terminal = !matches!(message, RequestBodyMessage::Chunk(_));
        let sent = tokio::select! {
            sent = tx.send(message) => sent,
            () = cancelled_or_pending(control.as_deref()) => return None,
        };
        if sent.is_err() || terminal {
            return failure;
        }
        forwarded.fetch_add(length, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The admission and the feed of a streaming upload lane whose job runs in
/// one phase ([`admit_upload_job`], [`upload_feed`]): `admit` submits the
/// lane's job with the receiving end of the body's channel (and the
/// upload's cancel control, when the client sent one), then the multipart
/// field is moved into that channel chunk by chunk until the job answers.
/// `Err` is an answer already: a refusal at admission, or a queued job
/// withdrawn because its body failed before a worker took it, which
/// `map_err` renders.
async fn feed_upload<X, A>(
    events: Option<tokio::sync::broadcast::Sender<String>>,
    tracking: Option<crate::routes::transfer::TransferTracking>,
    field: Field<'_>,
    map_err: impl Fn(&chan_workspace::ChanError) -> Response,
    admit: A,
) -> Result<FedUpload<X>, Response>
where
    A: FnOnce(
        mpsc::Receiver<RequestBodyMessage>,
        Option<&crate::routes::transfer::UploadControl>,
    ) -> Result<crate::bulk_transfer::BulkJob<X>, Box<Response>>,
{
    let (tx, rx) = mpsc::channel(8);
    let (mut admission, control) = admit_upload_job(events, tracking, |control| admit(rx, control))
        .map_err(|response| *response)?;
    let forwarded = std::sync::atomic::AtomicU64::new(0);
    let feed = upload_feed(field, tx, control, &forwarded);
    tokio::pin!(feed);
    let outcome = tokio::select! {
        outcome = admission.job.settled() => outcome,
        failure = &mut feed => {
            if let Some(error) = failure {
                if admission.job.withdraw_queued() {
                    return Err(map_err(&incomplete_body(error)));
                }
            }
            admission.job.settled().await
        },
    };
    Ok(FedUpload {
        admission,
        outcome,
        forwarded: forwarded.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// The answer to an upload's job. `stalled` names the stall when the client
/// stopped sending for the lane's no-progress bound.
pub(crate) fn render_upload<T: Serialize>(
    outcome: crate::bulk_transfer::BulkOutcome<chan_workspace::Result<T>>,
    map_err: impl Fn(&chan_workspace::ChanError) -> Response,
    stalled: impl FnOnce() -> chan_workspace::ChanError,
) -> Response {
    match outcome {
        crate::bulk_transfer::BulkOutcome::Done(Ok(upload)) => Json(upload).into_response(),
        crate::bulk_transfer::BulkOutcome::Done(Err(error)) => map_err(&error),
        crate::bulk_transfer::BulkOutcome::ClientCancelled => {
            map_err(&crate::routes::transfer::client_cancelled_body())
        }
        // A lane shutdown and a panicked job, like a cancel, mean the write
        // did not complete and nothing was persisted, and neither is the
        // client's end, so the caller is told to retry rather than given a
        // result that never existed.
        crate::bulk_transfer::BulkOutcome::Cancelled => upload_incomplete(),
        // The client stopped sending for the lane's no-progress bound, which
        // ends its own request: each lane renders it as the body's timeout.
        crate::bulk_transfer::BulkOutcome::Stalled => map_err(&stalled()),
    }
}

/// The answer to an upload no result exists for: its lane shut down, its
/// job or its finalizer did not return.
pub(crate) fn upload_incomplete() -> Response {
    err(
        StatusCode::SERVICE_UNAVAILABLE,
        "upload did not complete".into(),
    )
}

/// The write conflict of an upload of `rel` that did not complete because
/// the path no longer named what the upload was judged, staged or published
/// against: 409 `write_conflict`, in a sentence naming the path, with the
/// time of the file there now. Both tenants' upload lanes answer it. The
/// sentence does not say that nothing was written: a judged replace that
/// lost and an upload whose folder moved wrote nothing at the path, but a
/// create that copied into a destination it made, and lost it to another
/// writer before the copy was proved, did write there.
pub(crate) fn upload_write_conflict(rel: &str, current_mtime_ns: Option<i64>) -> Response {
    err_code(
        StatusCode::CONFLICT,
        format!(
            "{rel} changed on disk while the upload was received; what is there now was kept \
             and the upload did not complete"
        ),
        "write_conflict",
        WriteConflictBody {
            current_mtime: current_mtime_ns.map(|ns| ns / 1_000_000_000),
            current_mtime_ns: current_mtime_ns.map(|ns| ns.to_string()),
            current_authority_version: None,
            current_authority_epoch: None,
            disk_conflicted: false,
            conflict_disk_mtime_ns: None,
            conflict_disk_side: None,
        },
    )
}

pub(crate) fn upload_leaf_filename(original_name: &str) -> chan_workspace::Result<String> {
    let leaf = original_name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    if leaf.is_empty() {
        return Err(chan_workspace::ChanError::PathEmpty);
    }
    if leaf == "." || leaf == ".." || leaf.contains('\0') {
        return Err(chan_workspace::ChanError::PathEscape);
    }
    chan_workspace::fs_ops::validate_rel(leaf)?;
    Ok(leaf.to_string())
}

#[derive(Deserialize)]
pub struct MoveBody {
    pub(crate) from: String,
    pub(crate) to: String,
    #[serde(flatten)]
    pub(crate) tag: WorkspaceMutationTag,
}

#[derive(Serialize, Default)]
pub(crate) struct MoveResponse {
    pub(crate) items: Vec<MoveItem>,
    pub(crate) renamed: Vec<(String, String)>,
    pub(crate) rewritten: Vec<String>,
    pub(crate) conflicts: Vec<String>,
}

/// Multi-entry move/copy for the File Browser clipboard + multi-drag
/// (FB capabilities). `op` selects move (cut/paste, drag) vs copy
/// (copy/paste); `sources` are the workspace-rooted POSIX paths of the
/// selection; `dest_dir` is the target directory ("" = workspace root).
#[derive(Deserialize)]
pub struct TransferBody {
    pub(crate) op: TransferOp,
    pub(crate) sources: Vec<String>,
    pub(crate) dest_dir: String,
    #[serde(flatten)]
    pub(crate) tag: WorkspaceMutationTag,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TransferOp {
    Move,
    Copy,
}

#[derive(Serialize, Default)]
pub(crate) struct TransferResponse {
    pub(crate) items: Vec<MoveItem>,
    /// Completed source/destination pairs in request order, with collision-suffixed destinations.
    pub(crate) moved: Vec<TransferItem>,
    /// Sources skipped because the destination is their current parent (a no-op move). An error fails the batch with no partial response: a move's items renamed before one refused at its rename stay applied, a move one of whose items its seal could not plan renamed nothing, and a copy's earlier items stay published only where its publication failed, a copy refused before it publishes having published nothing.
    pub(crate) skipped: Vec<String>,
    /// Link-rewrite conflicts of the move's one link rewrite over all its moved entries, in the order it visits its notes: first those a live session held when the move planned or holds once it lets go, then the others, each group sorted by path, the notes a stop of the pass left unvisited following in that order. A conflict is a note another writer changed, one gone, one planning left with nothing to compare its file with (no regular file at planning, or no identity pin), listed unvisited even where a live session holds it once the move lets go, one not admitted by its deadline, refused at once in a gate a reset or an import has closed or admitted in another generation than the move's, one whose stored history's load did not answer by the cutoff, was refused or failed, one whose lookup of the session at it did not answer by the cutoff or failed, a pinned one a removed session or a history with no live session held at its visit, one whose rewrite failed or may have landed unconfirmed, a live one whose session at its visit was not the object planning, or the link rewrite as it began, met (none, or one closed and attached again since), one whose write through its session was refused (its head moved since the rewrite read it and, by pushes on the same object, at each try again until the cutoff, among others), did not reach its file or was not recorded, one a close of the editors or the move's cutoff left unvisited, and one whose visit had not answered by the cutoff, which may hold the new text a moment after the answer.
    pub(crate) conflicts: Vec<String>,
}

/// The entry itself, including a directory with no descendant files.
/// A flush-before-rename move carries no editor history.
#[derive(Serialize)]
pub(crate) struct MoveItem {
    from: FileIdentity,
    to: FileIdentity,
    intent_id: Option<String>,
}

impl TransferItem {
    pub(crate) fn moved(&self, intent_id: Option<String>) -> MoveItem {
        MoveItem {
            from: FileIdentity::workspace(self.from.clone()),
            to: FileIdentity::workspace(self.to.clone()),
            intent_id,
        }
    }
}

#[derive(Serialize, PartialEq, Eq)]
pub(crate) struct TransferItem {
    pub(crate) from: String,
    pub(crate) to: String,
}

/// Basename of a workspace-rooted POSIX path.
pub(crate) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Parent dir of a workspace-rooted POSIX path ("" for a top-level entry).
pub(crate) fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// `POST /api/session-conflicts/resolve`: the request's body, bound to the
/// row's admit, for [`TenantWorkspace::op_resolve_conflict`].
pub async fn api_resolve_session_conflict(
    row: Row<endpoint::PostSessionConflictsResolve>,
    State(state): State<Arc<AppState>>,
    Json(body): Json<ConflictResolutionBody>,
) -> Response {
    state
        .workspace
        .op_resolve_conflict(&state, row.admit(body))
        .await
}

/// `POST /api/fs`: the request's query and body, bound to the row's admit,
/// for [`TenantWorkspace::op_create_path`].
pub async fn api_create_file(
    row: Row<endpoint::PostFs>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(body): Json<CreateBody>,
) -> Response {
    state
        .workspace
        .op_create_path(&state, row.admit((window, body)))
        .await
}

/// `GET /api/fs/{*path}`, and the HEAD the same route answers: the path the
/// request names, its query and its headers go to the row's resolver, and
/// this runs the arm the resolver picked. A file of the workspace is read by
/// [`TenantWorkspace::op_read_file`] and a file of a draft by
/// [`TenantWorkspace::op_read_draft`], each on the admit that holds what the
/// request carried; `root=filesystem` with `download` is the filesystem's
/// download of the path, which runs no operation of the workspace.
pub async fn api_read_file(
    row: Row<endpoint::GetFsPath>,
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
    Query(query): Query<ReadFileQuery>,
    headers: HeaderMap,
) -> Response {
    let input = GetFsPathInput {
        path,
        query,
        headers,
    };
    match row.resolve(input).await {
        GetFsPathArms::Workspace(admit) => state.workspace.op_read_file(&state, admit).await,
        GetFsPathArms::Draft(admit) => state.workspace.op_read_draft(&state, admit).await,
        GetFsPathArms::Filesystem { path, headers } => {
            crate::routes::transfer::filesystem_download_response(&state, &path, &headers).await
        }
        GetFsPathArms::Refused(refusal) => refusal,
    }
}

/// `POST /api/fs/upload`: the request's query, its headers and its multipart
/// body go to the row's resolver. An upload into the workspace is run by
/// [`TenantWorkspace::op_upload_file`] on the admit that holds what the
/// request carried. An upload that names the filesystem root
/// (`root=filesystem`) is run or refused inside the resolver, which reads
/// the directory the body names to say where the upload lands, and this
/// answers what the resolver answered.
pub async fn api_upload_file(
    row: Row<endpoint::PostFsUpload>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<UploadRootQuery>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    let input = PostFsUploadInput {
        query,
        headers,
        multipart,
    };
    match row.resolve(input).await {
        PostFsUploadArms::Workspace(admit) => state.workspace.op_upload_file(&state, admit).await,
        PostFsUploadArms::Filesystem(answer) | PostFsUploadArms::Refused(answer) => answer,
    }
}

/// `DELETE /api/fs/{*path}`: the request's query and the path it names, bound
/// to the row's admit, for [`TenantWorkspace::op_delete_path`].
pub async fn api_delete_file(
    row: Row<endpoint::DeleteFsPath>,
    State(state): State<Arc<AppState>>,
    Query(query): Query<DeleteFileQuery>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    state
        .workspace
        .op_delete_path(&state, row.admit((query, path)))
        .await
}

/// `PUT /api/fs/{*path}`: the path the request names, its query and its body
/// go to the row's resolver, and this runs the arm the resolver picked. A
/// file of the workspace is written by [`TenantWorkspace::op_write_file`] and
/// a file of a draft by [`TenantWorkspace::op_draft_write`], each on the
/// admit that holds what the request carried.
pub async fn api_write_file(
    row: Row<endpoint::PutFsPath>,
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
    Query(query): Query<WriteFileQuery>,
    body: Body,
) -> Response {
    match row.resolve(PutFsPathInput { path, query, body }).await {
        PutFsPathArms::Workspace(admit) => state.workspace.op_write_file(&state, admit).await,
        PutFsPathArms::Draft(admit) => state.workspace.op_draft_write(&state, admit).await,
        PutFsPathArms::Refused(refusal) => refusal,
    }
}

/// `POST /api/move`: the request's query and body, bound to the row's admit,
/// for [`TenantWorkspace::op_move_paths`].
pub async fn api_move(
    row: Row<endpoint::PostMove>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    Json(body): Json<MoveBody>,
) -> Response {
    state
        .workspace
        .op_move_paths(&state, row.admit((window, body)))
        .await
}

/// `POST /api/fs/transfer`: the request's query, headers and body, bound to
/// the row's admit, for [`TenantWorkspace::op_transfer_paths`].
pub async fn api_fs_transfer(
    row: Row<endpoint::PostFsTransfer>,
    State(state): State<Arc<AppState>>,
    Query(window): Query<MutationWindowQuery>,
    headers: HeaderMap,
    Json(body): Json<TransferBody>,
) -> Response {
    state
        .workspace
        .op_transfer_paths(&state, row.admit((window, headers, body)))
        .await
}

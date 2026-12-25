//! MCP server: stdio transport that exposes the chan-llm tool sandbox
//! as a Model Context Protocol service.
//!
//! Two consumers use this:
//!
//!   - The `chan-llm-mcp` binary, which any MCP client (Claude
//!     Desktop, Claude Code, Cursor, Continue, ...) can spawn against
//!     a chan workspace to gain chan-workspace-sandboxed file access.
//!   - The `chan __mcp` subcommand and chan-server MCP bridge, which
//!     host the same tool service for external agents without
//!     reopening the workspace.
//!
//! Tools exposed: `read_file`, `write_file`, `list_files`,
//! `resolve_path`, `workspace_search`, report tools, and
//! `read_media`. The JSON tools route through `tools::execute`;
//! `read_media` is the binary media read path: it pulls bytes
//! through `Workspace::read` (path sandbox, regular-file gate, lstat)
//! and returns base64-encoded MCP image content or PDF blob
//! resources, capped at `max_media_bytes` (default 10 MiB,
//! configurable by the server builder or `--max-media-bytes`).
//!
//! A hosted chan server builds its server with [`Server::hosted`], which sends `read_file` and `write_file` to a [`HostedText`] adapter instead: the server owns the documents' lineage and settlement, and this module checks and translates what crosses.

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use base64::engine::Engine as _;
use chan_workspace::Workspace;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{Content, ErrorData, ResourceContents},
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::stdio,
    RoleServer, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::LlmError;
use crate::tools::{self, HostedBase, ToolContext, WorkspaceSearchParams};

const MCP_FRAME_HEADER_LIMIT: usize = 8192;
const MCP_FRAME_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Default hard cap on a single `read_media` response, in bytes.
/// 10 MiB covers common image and PDF attachment reads with margin
/// for base64's ~33% inflation; oversized media surfaces as an
/// `invalid_params` error so the model can recover instead of
/// bloating a single tool turn. Overridable via
/// `Server::with_max_media_bytes` or `--max-media-bytes` on the
/// standalone binary.
pub const DEFAULT_MCP_MEDIA_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Extension -> MIME table for `read_media` image responses: the
/// chan-workspace `FileClass::Image` set minus BMP, which classifies
/// as an image there but has no entry here, so `read_media` refuses
/// it as an unsupported media extension.
const IMAGE_EXTENSIONS: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
    ("svg", "image/svg+xml"),
    ("avif", "image/avif"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image(&'static str),
    Pdf,
}

/// Returns the image MIME type for `rel` when its extension is in
/// chan-workspace's Image class. The comparison lowercases;
/// `image.PNG` and `image.png` both match. Does not touch the
/// filesystem.
fn supported_image_mime(rel: &str) -> Option<&'static str> {
    let dot = rel.rfind('.')?;
    let ext = &rel[dot + 1..];
    if ext.is_empty() {
        return None;
    }
    let lower = ext.to_ascii_lowercase();
    IMAGE_EXTENSIONS
        .iter()
        .find_map(|(e, m)| if *e == lower { Some(*m) } else { None })
}

fn media_kind_for_path(rel: &str) -> Option<MediaKind> {
    match chan_workspace::fs_ops::classify(rel) {
        chan_workspace::FileClass::Image => supported_image_mime(rel).map(MediaKind::Image),
        chan_workspace::FileClass::Pdf => Some(MediaKind::Pdf),
        _ => None,
    }
}

// Note: we deliberately do NOT bring `crate::error::Result` into scope.
// The `#[tool_handler]` macro expands to code that uses bare `Result`,
// which would otherwise resolve to chan-llm's `Result<T, LlmError>`
// instead of `std::result::Result<T, ErrorData>` and break the trait
// bound. Use fully qualified `crate::error::Result` where needed.

/// What a tool resolves its workspace through, in async code, as it runs.
type WorkspaceResolver = dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Arc<Workspace>>> + Send>>
    + Send
    + Sync;

/// The future a [`HostedText`] call returns.
///
/// rmcp boxes each tool future as a `Send` future borrowing the server, so this one borrows the adapter the same way and nests in it: a call needs no `'static` clone of the adapter's state. `async fn` in a trait would not be object safe.
pub type HostedFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, HostedTextError>> + Send + 'a>>;

/// Text reads and writes of a hosted chan server, which owns its documents' lineage, admission and settlement.
///
/// A [`Server::hosted`] server answers `read_file` and `write_file` through this adapter and never through its workspace resolver, and polls the returned future on the request's own task, never on the blocking pool. The server checks every page and base that crosses and translates every error, but it cannot see the adapter's side, so an implementation must:
///
/// - Return a lazy future: `read` and `write` only build it, and all work runs when it is polled.
/// - Never block a runtime worker in the future.
/// - Answer `Busy` only before it issues a mutation.
/// - Check `cancel` cooperatively, and last at the issue point immediately before issuing a mutation, answering `Cancelled` if it is set there.
/// - Own an issued mutation in a spawned task, so dropping the future ends only the wait, and settle and report a known landing even with `cancel` set.
/// - Answer `Closed` when the per-call weak tenant lookup fails, and never fall back to a raw writer.
/// - Fill every base's `path` with the canonical workspace key from the held lookup, never a diagnostic, a host path, the caller's spelling or a caller-supplied base.
/// - On a surface without document lineage (a drawing, or a cold file without authority), answer a supplied `expected_base` with `Stale { current_base: None }` before issue, even when a valid `expected_mtime_ns` is also supplied.
/// - Report a top-level `mtime_ns` only with independent proof that the file on disk holds exactly the served or written bytes at that time, and omit it otherwise. A matching checkpoint is not that proof: LF normalization can leave the disk bytes different, a drawing's view exposes its last flushed time while dirty, and a cold bounded read stats only before it reads.
///
/// Setting `cancel` carries no wake: after the request's token fires, the server sets the flag and keeps awaiting the future, so a call parked before issue ends only when its own wait ends, and every wait before issue must be bounded, answering `Busy`.
///
/// The server also sets `cancel` when the call returns or its request drops, so the flag means the request no longer waits for the answer, not only that it was cancelled.
pub trait HostedText: Send + Sync {
    /// Read the page of `path` that starts at byte `offset`, cut with [`crate::tools::text_page`] or the bounded disk read. `expected_base`, when given, is the base the caller holds for that page.
    fn read(
        &self,
        path: String,
        offset: u64,
        expected_base: Option<HostedBase>,
        cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedPage>;

    /// Replace the text of `path` with `content`, applying only while `expected_base` and `expected_mtime_ns`, each when given, are current.
    fn write(
        &self,
        path: String,
        content: String,
        expected_base: Option<HostedBase>,
        expected_mtime_ns: Option<i64>,
        cancel: Arc<AtomicBool>,
    ) -> HostedFuture<'_, HostedWritten>;
}

/// A page a [`HostedText`] read serves, captured together from one view of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedPage {
    /// UTF-8 text from the requested offset, at most `READ_FILE_CAP_BYTES` bytes.
    pub content: String,
    /// Bytes of the whole text served: a document's current text with LF line endings, a drawing's serialized scene view, or a cold file's disk bytes.
    pub size: u64,
    /// The file's time, only under the proof the trait requires.
    pub mtime_ns: Option<i64>,
    /// The document version the page was cut from; `None` for a drawing or a cold file without authority.
    pub base: Option<HostedBase>,
}

/// What a [`HostedText`] write reports once it applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedWritten {
    /// The file's time, only under the proof the trait requires.
    pub mtime_ns: Option<i64>,
    /// The base captured when the write was accepted, never a later flush view; `None` where the surface has no document lineage.
    pub applied_base: Option<HostedBase>,
}

/// Why a [`HostedText`] call answered no page or landing.
///
/// `Stale`, `Busy`, `Unflushed` and `Unrecorded` each state an outcome a client acts on, so they reach it with a stable `data.code`, even for a cancelled request. `Cancelled` and `Closed` answer as the resolver path does, and `Other` carries an ordinary error, sanitized at the boundary.
#[derive(Debug, thiserror::Error)]
pub enum HostedTextError {
    /// `expected_base` is not current. `current_base` is the page's base, or `None` where the surface has no document lineage.
    #[error("stale base")]
    Stale { current_base: Option<HostedBase> },
    /// The path is busy; nothing was issued.
    #[error("path busy")]
    Busy,
    /// The write applied but its publication to disk is unconfirmed. `applied_base` is the base captured on application, `None` for a drawing.
    #[error("write unflushed")]
    Unflushed { applied_base: Option<HostedBase> },
    /// The write's outcome is unknown.
    #[error("write unrecorded")]
    Unrecorded,
    /// The request was cancelled before any mutation was issued.
    #[error("request cancelled")]
    Cancelled,
    /// The tenant is gone.
    #[error("workspace is closed")]
    Closed,
    #[error(transparent)]
    Other(#[from] LlmError),
}

/// MCP server handle. Each tool resolves the workspace as it runs, then
/// runs its body on the blocking pool, preserving chan-workspace's path
/// sandbox, special-file refusal, and editable-text gate.
///
/// `new` retains an owner for standalone hosting. A tenant resolver reads
/// its live cell so workspace swaps serialize with tool admission and
/// unmount can clear the owner independently of idle sessions; it waits for
/// a swap in async code, so no thread of the blocking pool waits for it.
///
/// A [`Server::hosted`] server answers `read_file` and `write_file` through its [`HostedText`] adapter on the request's task instead.
#[derive(Clone)]
pub struct Server {
    workspace_for: Arc<WorkspaceResolver>,
    /// The hosted chan server's text adapter; `None` on a standalone server, whose text tools run through `tools::execute` as outside authors.
    hosted: Option<Arc<dyn HostedText>>,
    /// Hard cap on a single `read_media` response, in bytes. Set via
    /// `with_max_media_bytes`; defaults to
    /// `DEFAULT_MCP_MEDIA_MAX_BYTES`. Lives on the server (not the
    /// `ToolContext`) because it's an MCP-surface policy, not a
    /// chan-workspace invariant: the same `Workspace` can host a server with
    /// a different cap.
    max_media_bytes: u64,
}

impl Server {
    /// Own the workspace for standalone MCP hosting.
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self::from_resolver(move || Some(workspace.clone()))
    }

    /// Resolve the current tenant workspace as each tool runs, through a
    /// resolver that answers at once. It must clone through the tenant cell
    /// without waiting for it and return `None` after unmount.
    pub fn from_resolver<F>(workspace_for: F) -> Self
    where
        F: Fn() -> Option<Arc<Workspace>> + Send + Sync + 'static,
    {
        Self::from_async_resolver(move || std::future::ready(workspace_for()))
    }

    /// Resolve the current tenant workspace as each tool runs, before its
    /// body takes a thread of the blocking pool: the resolver may wait, in
    /// async code, for a swap of the tenant's cell to install its
    /// replacement. It must return `None` after unmount. A request waiting
    /// in the resolver holds no workspace; one queued for a thread of the
    /// pool holds the workspace it resolved, as a running body does.
    pub fn from_async_resolver<F, Resolved>(workspace_for: F) -> Self
    where
        F: Fn() -> Resolved + Send + Sync + 'static,
        Resolved: std::future::Future<Output = Option<Arc<Workspace>>> + Send + 'static,
    {
        Self {
            workspace_for: Arc::new(move || Box::pin(workspace_for())),
            hosted: None,
            max_media_bytes: DEFAULT_MCP_MEDIA_MAX_BYTES,
        }
    }

    /// Serve a hosted chan server's tenant: `read_file` and `write_file` go to `text`, and the other tools resolve the workspace through `workspace_for` as [`Server::from_async_resolver`] describes.
    pub fn hosted<F, Resolved>(workspace_for: F, text: Arc<dyn HostedText>) -> Self
    where
        F: Fn() -> Resolved + Send + Sync + 'static,
        Resolved: std::future::Future<Output = Option<Arc<Workspace>>> + Send + 'static,
    {
        Self {
            hosted: Some(text),
            ..Self::from_async_resolver(workspace_for)
        }
    }

    /// Override the per-response `read_media` byte cap. A caller that keeps
    /// the default gets [`DEFAULT_MCP_MEDIA_MAX_BYTES`]; the standalone
    /// binary's `--max-media-bytes` is the one caller that sets it.
    pub fn with_max_media_bytes(mut self, n: u64) -> Self {
        self.max_media_bytes = n;
        self
    }

    /// Run the server on stdio. JSON-RPC frames in on stdin, out on
    /// stdout; rmcp's internal tracing goes to stderr. Blocks until
    /// the client disconnects.
    pub async fn serve_stdio(self) -> crate::error::Result<()> {
        let (reader, writer) = stdio();
        self.serve_io(reader, writer).await
    }

    /// Run the server over an arbitrary async read/write pair. Used
    /// by chan-server to host the MCP service over a Unix-domain
    /// socket so each agent session can connect without trying to
    /// reopen the workspace (which would deadlock against the parent
    /// process's per-workspace flock). Blocks until the client closes
    /// its end of the transport.
    pub async fn serve_io<R, W>(self, reader: R, writer: W) -> crate::error::Result<()>
    where
        R: tokio::io::AsyncRead + Send + Unpin + 'static,
        W: tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let (reader, writer, framed_tasks) = adapt_mcp_transport(reader, writer).await?;
        let svc = self
            .serve((reader, writer))
            .await
            .map_err(|e| LlmError::Mcp(format!("serve: {e}")))?;
        svc.waiting()
            .await
            .map_err(|e| LlmError::Mcp(format!("waiting: {e}")))?;
        drop(framed_tasks);
        Ok(())
    }
}

struct FramedTasks {
    inbound: tokio::task::JoinHandle<()>,
    outbound: tokio::task::JoinHandle<()>,
}

impl Drop for FramedTasks {
    fn drop(&mut self) {
        self.inbound.abort();
        self.outbound.abort();
    }
}

async fn adapt_mcp_transport<R, W>(
    mut reader: R,
    writer: W,
) -> crate::error::Result<(
    Box<dyn AsyncRead + Send + Unpin>,
    Box<dyn AsyncWrite + Send + Unpin>,
    Option<FramedTasks>,
)>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let mut first = [0u8; 1];
    let n = reader
        .read(&mut first)
        .await
        .map_err(|e| LlmError::Mcp(format!("read transport prelude: {e}")))?;
    if n == 0 {
        return Ok((Box::new(Cursor::new(Vec::new())), Box::new(writer), None));
    }
    let first = first[0];
    let prefixed = Cursor::new(vec![first]).chain(reader);
    if first != b'C' && first != b'c' {
        return Ok((Box::new(prefixed), Box::new(writer), None));
    }

    let (rmcp_in_reader, rmcp_in_writer) = tokio::io::duplex(64 * 1024);
    let (rmcp_out_reader, rmcp_out_writer) = tokio::io::duplex(64 * 1024);
    let inbound = tokio::spawn(async move {
        let _ = content_length_to_lines(prefixed, rmcp_in_writer).await;
    });
    let outbound = tokio::spawn(async move {
        let _ = lines_to_content_length(rmcp_out_reader, writer).await;
    });
    Ok((
        Box::new(rmcp_in_reader),
        Box::new(rmcp_out_writer),
        Some(FramedTasks { inbound, outbound }),
    ))
}

async fn content_length_to_lines<R, W>(mut reader: R, mut writer: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let header = match read_frame_header(&mut reader).await? {
            Some(header) => header,
            None => return Ok(()),
        };
        let len = parse_content_length(&header)?;
        if len > MCP_FRAME_BODY_LIMIT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "mcp frame body too large",
            ));
        }
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).await?;
        // The service reads one message per line, and a framed body may be
        // pretty-printed JSON. A raw CR or LF can only sit between JSON tokens
        // (inside a string it must be escaped), so it becomes a space and the
        // message stays byte-for-byte equivalent JSON on a single line.
        for byte in &mut body {
            if matches!(*byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
        writer.write_all(&body).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
    }
}

async fn lines_to_content_length<R, W>(mut reader: R, mut writer: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        line.clear();
        loop {
            let n = reader.read(&mut byte).await?;
            if n == 0 {
                return Ok(());
            }
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
            if line.len() > MCP_FRAME_BODY_LIMIT {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "mcp line body too large",
                ));
            }
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let header = format!("Content-Length: {}\r\n\r\n", line.len());
        writer.write_all(header.as_bytes()).await?;
        writer.write_all(&line).await?;
        writer.flush().await?;
    }
}

async fn read_frame_header<R>(reader: &mut R) -> std::io::Result<Option<Vec<u8>>>
where
    R: AsyncRead + Unpin,
{
    let mut header = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = reader.read(&mut byte).await?;
        if n == 0 {
            if header.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "partial mcp frame header",
            ));
        }
        header.push(byte[0]);
        if header.len() > MCP_FRAME_HEADER_LIMIT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "mcp frame header too large",
            ));
        }
        if header.ends_with(b"\r\n\r\n") || header.ends_with(b"\n\n") {
            return Ok(Some(header));
        }
    }
}

fn parse_content_length(header: &[u8]) -> std::io::Result<usize> {
    let header = std::str::from_utf8(header)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 header"))?;
    for line in header.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "bad content length")
            });
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "missing content length",
    ))
}

// ---- tool param schemas -----------------------------------------------
//
// Descriptions on the params types are surfaced to the MCP client
// as JSON-schema field descriptions; the tool-level descriptions
// (the `prompts::*_DESC` constants) explain the action itself, so
// the field descriptions stay terse.

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadFileParams {
    /// POSIX-style path in chan's public namespace.
    pub path: String,
    /// Byte offset at a UTF-8 character boundary.
    #[serde(default, deserialize_with = "deserialize_read_file_offset")]
    pub offset: Option<u64>,
    /// Hosted chan servers only: the `base` of an earlier page of this path, to read a later page of the same version. Standalone servers refuse it.
    #[serde(default)]
    pub expected_base: Option<HostedBase>,
}

fn deserialize_read_file_offset<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    value
        .as_u64()
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("invalid offset: expected a non-negative integer"))
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WriteFileParams {
    /// POSIX-style path in chan's public namespace. Must be
    /// editable UTF-8 text according to chan-workspace.
    pub path: String,
    /// Full new file content. Partial diffs are not supported.
    pub content: String,
    /// Optional optimistic-concurrency token. When set, the write
    /// only succeeds if the file's current mtime (in nanoseconds)
    /// equals this value. Use the `mtime_ns` from your prior
    /// `read_file` response. On mismatch the call returns an
    /// error and the caller should re-read.
    #[serde(default)]
    pub expected_mtime_ns: Option<i64>,
    /// Hosted chan servers only: the `base` from your last read_file of this path; the write applies only while it is current. Standalone servers refuse it.
    #[serde(default)]
    pub expected_base: Option<HostedBase>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListFilesParams {
    /// Optional POSIX rel-path prefix to scope the listing to a
    /// subdirectory. Empty / omitted lists the whole workspace (capped).
    /// An in-root `.Drafts/` is ordinary content; sidecar drafts are excluded.
    #[serde(default)]
    pub prefix: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResolvePathParams {
    /// POSIX-style path in chan's public namespace; resolves under the
    /// user root. It cannot resolve a sidecar draft.
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadMediaParams {
    /// POSIX-style path in chan's public namespace. Must be an image
    /// or PDF class path according to chan-workspace.
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RepoReportParams {
    /// Optional POSIX rel-path prefix to scope the snapshot to a
    /// subdirectory.
    #[serde(default)]
    pub prefix: Option<String>,
    /// Optional explicit list of POSIX rel-paths. When non-empty,
    /// takes precedence over `prefix`.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Include per-file rows in the response (capped at 200).
    /// Default false: only totals, per-language roll-ups, and the
    /// COCOMO summary are returned.
    #[serde(default)]
    pub include_files: Option<bool>,
}

// ---- tool dispatch ----------------------------------------------------

// Tool descriptions duplicate `crate::prompts::*_DESC` as string
// literals here because rmcp-macros 1.6's `#[tool(description =
// ...)]` only parses string literals (darling's FromMeta<String>
// rejects const paths). The `mcp_descriptions_match_prompts` test
// below pins the two copies together so a drift breaks the build.
#[tool_router]
impl Server {
    #[tool(description = "\
Read the UTF-8 content of a file in the active workspace. The path is \
POSIX-style in chan's public namespace. Returns { path, content, size } \
plus `mtime_ns` when the server knows the file's time. Pass optional \
`offset` as a byte position at a UTF-8 character boundary to read a \
later page. Each page reads at most 256 KiB, cut back to a character \
boundary. `size` and `offset` count bytes of the whole text served: the \
file on disk, a drawing's serialized scene view, or, for a document open \
on a hosted chan server, its current text with LF line endings, which \
can differ from the disk bytes. When bytes follow, the response includes \
`truncated: true`, `next_offset` for the next call, and a `note` about \
the cap. An offset inside a character errors and names its first byte; \
an offset at or past the end returns empty content with the current \
size. Pass `mtime_ns` back on `write_file` as `expected_mtime_ns` to \
detect concurrent edits. A hosted chan server omits `mtime_ns` unless it \
can prove the file on disk holds the served text, as it cannot while a \
document has unsaved or conflicted edits, and adds `base` to a page of a \
document; pass `base` back as `expected_base` for later pages and on \
write_file. Drawings and files outside chan's documents carry no `base`. \
Standalone servers refuse `expected_base`.")]
    async fn read_file(
        &self,
        Parameters(p): Parameters<ReadFileParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<String, ErrorData> {
        if let Some(text) = &self.hosted {
            let call = HostedCall::Read {
                path: p.path,
                offset: p.offset.unwrap_or(0),
                expected_base: p.expected_base,
            };
            return run_hosted(&**text, call, context).await;
        }
        let mut args = serde_json::json!({"path": p.path});
        if let Some(offset) = p.offset {
            args["offset"] = serde_json::json!(offset);
        }
        if let Some(base) = p.expected_base {
            args["expected_base"] = forward_expected_base(base)?;
        }
        run_tool("read_file", args, self.workspace_for.clone(), context).await
    }

    #[tool(description = "\
Replace the content of a file in the active workspace (creates the \
parent directory if needed). The path is POSIX-style in chan's \
public namespace and must be \
classified by chan-workspace as editable UTF-8 text (.md, .txt, source \
and config text such as .rs or .json, or known text basenames like \
Makefile). Content over 2 MiB is refused for both new and existing \
files. Pass `expected_mtime_ns` (from \
your earlier read_file response) to make the write a \
compare-and-swap; on conflict the call errors and you can re-read \
before retrying. Writes apply immediately. When a request touches \
multiple files or looks destructive, present a numbered plan and \
wait for the user's confirmation before any write_file call. On a hosted \
chan server pass a document page's `base` as `expected_base`: the write \
applies only while that base is current. A document write's answer can \
carry `applied_base`, plus `mtime_ns` when the server can prove the file \
on disk holds the written text. The four typed errors carry `data.code`: \
`stale_base` (re-read from offset 0), `path_busy` (retry shortly), \
`write_unflushed` (applied but not confirmed on disk; do not replay), \
`write_unrecorded` (outcome unknown; re-read before any retry); other \
tool failures carry no `data` and parameter errors retain -32602. \
Standalone servers refuse `expected_base`.")]
    async fn write_file(
        &self,
        Parameters(p): Parameters<WriteFileParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<String, ErrorData> {
        if let Some(text) = &self.hosted {
            let call = HostedCall::Write {
                path: p.path,
                content: p.content,
                expected_base: p.expected_base,
                expected_mtime_ns: p.expected_mtime_ns,
            };
            return run_hosted(&**text, call, context).await;
        }
        let mut args = serde_json::json!({"path": p.path, "content": p.content});
        if let Some(mtime_ns) = p.expected_mtime_ns {
            args["expected_mtime_ns"] = serde_json::json!(mtime_ns);
        }
        if let Some(base) = p.expected_base {
            args["expected_base"] = forward_expected_base(base)?;
        }
        run_tool("write_file", args, self.workspace_for.clone(), context).await
    }

    #[tool(description = "\
List files in the active workspace as { entries, count, total }. \
Pass an optional `prefix` (POSIX rel-path) to scope the listing to \
a subdirectory; omit it to list the whole user-root workspace. \
An in-root `.Drafts/` folder is ordinary content; sidecar drafts \
are outside this path namespace until promotion. Listings are \
capped at 2,000 entries; if `truncated` \
is true, narrow with a prefix or call workspace_search instead.")]
    async fn list_files(
        &self,
        Parameters(p): Parameters<ListFilesParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<String, ErrorData> {
        let mut args = serde_json::json!({});
        if let Some(prefix) = p.prefix {
            args["prefix"] = serde_json::Value::String(prefix);
        }
        run_tool("list_files", args, self.workspace_for.clone(), context).await
    }

    #[tool(description = "\
Resolve a chan public path to a host filesystem path. Use this only \
when you need a real path for shell tools or terminal cwd. Normal \
content operations should keep using read_file, write_file, and \
list_files with chan paths. The path argument is POSIX-style in \
chan's public namespace and resolves under the user root. \
It cannot resolve a sidecar draft; an in-root path of the same name \
is separate user content.")]
    async fn resolve_path(
        &self,
        Parameters(p): Parameters<ResolvePathParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<String, ErrorData> {
        run_tool(
            "resolve_path",
            serde_json::json!({"path": p.path}),
            self.workspace_for.clone(),
            context,
        )
        .await
    }

    #[tool(description = "\
Search and traverse the active workspace with one bounded request. \
Use `query` for content or entity search and typed `from` selectors \
for exact file, directory, tag, mention, contact, or language starts. \
`domains` chooses returned content/entities; `depth`, `direction`, and \
`relationship_kinds` control traversal. The result includes content \
hits, entity matches, normalized graph nodes and relationships, \
effective limits, truncation, warnings, and structured errors. It \
also covers query-free entity browsing, backlinks, tag membership, \
contacts, language membership, linked media, and containment.")]
    async fn workspace_search(
        &self,
        Parameters(p): Parameters<WorkspaceSearchParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<String, ErrorData> {
        let args = serde_json::to_value(p).map_err(|error| {
            ErrorData::invalid_params(format!("invalid workspace_search args: {error}"), None)
        })?;
        run_tool(
            "workspace_search",
            args,
            self.workspace_for.clone(),
            context,
        )
        .await
    }

    #[tool(description = "\
Read a media file from the active workspace and return it as MCP media \
content. The path is POSIX-style in chan's public namespace and \
must be classified by chan-workspace as Image (.png, .jpg, .jpeg, \
.gif, .webp, .svg, .avif) or Pdf (.pdf); other extensions are \
refused (text files use read_file). Image responses are MCP image \
content blocks. PDF responses are MCP blob resources with \
application/pdf MIME type. Single-call cap defaults to 10 MiB; \
a file over the cap errors with `media too large` before any of it \
is read, its size taken from its metadata, so you can pick a \
smaller file (the host may have widened or narrowed this cap via \
config).")]
    async fn read_media(
        &self,
        Parameters(p): Parameters<ReadMediaParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<Content, ErrorData> {
        read_media_content(
            self.workspace_for.clone(),
            p.path,
            self.max_media_bytes,
            context,
        )
        .await
    }

    #[tool(description = "\
Snapshot the workspace's code/content report: per-file language, code \
lines, comments, blanks, a complexity heuristic (keyword count, \
not cyclomatic), plus per-language roll-ups and a Basic COCOMO \
cost estimate. The workspace maintains this index incrementally as \
files change, so the call is cheap to repeat. Use it when the user \
asks about repo size, language mix, where the code lives, or to \
scope a refactor. Optional args: `prefix` (POSIX rel-path) to \
limit the snapshot to a subdirectory, or `paths` (array) for an \
explicit file list. When both are present, `paths` wins. \
`include_files` (default false) controls whether the per-file rows \
are returned; leave it off for an overview, set true when you \
need to drill in. The per-file array is capped at 200 entries; if \
`truncated` is true, scope further with `prefix` or `paths`.")]
    async fn repo_report(
        &self,
        Parameters(p): Parameters<RepoReportParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<String, ErrorData> {
        let mut args = serde_json::json!({});
        if let Some(prefix) = p.prefix {
            args["prefix"] = serde_json::Value::String(prefix);
        }
        if let Some(paths) = p.paths {
            args["paths"] = serde_json::json!(paths);
        }
        if let Some(b) = p.include_files {
            args["include_files"] = serde_json::Value::Bool(b);
        }
        run_tool("repo_report", args, self.workspace_for.clone(), context).await
    }
}

#[tool_handler(
    name = "chan",
    instructions = "Tools for reading, writing, listing, searching, and resolving user-root paths in a chan markdown workspace. Content operations are sandboxed by chan-workspace. Cmd+N drafts live in a separate sidecar and these tools cannot address them until promotion; an in-root .Drafts/ folder is ordinary user content."
)]
impl ServerHandler for Server {}

/// Adapter: dispatch into `tools::execute`, then translate the
/// result `Json` and any `LlmError` into MCP-shaped responses.
///
/// Error messages are run through `mcp_safe_message` so chan-workspace's
/// Display strings (which may carry host absolute paths via
/// `SpecialFile.path` / `SymlinkEscape`) don't leak across the
/// MCP boundary. The MCP client may be a third-party process; we
/// surface the variant kind and the model-actionable bits, no host
/// filesystem layout.
async fn run_tool(
    name: &'static str,
    args: serde_json::Value,
    workspace_for: Arc<WorkspaceResolver>,
    context: RequestContext<RoleServer>,
) -> std::result::Result<String, ErrorData> {
    let ct = context.ct;
    #[cfg(test)]
    tests::gate_tool(&args).await;
    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelToolOnDrop(Arc::clone(&cancel));
    let body_ct = ct.clone();
    let body_cancel = Arc::clone(&cancel);
    if ct.is_cancelled() {
        return Err(ErrorData::internal_error("request cancelled", None));
    }
    let workspace = tokio::select! {
        biased;
        () = ct.cancelled() => return Err(ErrorData::internal_error("request cancelled", None)),
        workspace = workspace_for() => workspace,
    }
    .ok_or_else(|| ErrorData::internal_error("workspace is closed", None))?;
    let mut body = tokio::task::spawn_blocking(move || {
        if body_ct.is_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        #[cfg(any(test, feature = "test-hooks"))]
        let held = test_hooks::hold_tool(&workspace, &body_cancel);
        let answer = tools::execute(
            name,
            &args,
            &ToolContext::with_cancel(workspace, Arc::clone(&body_cancel)),
        )
        .map_err(|error| {
            // A set flag means the request was cancelled: a body that fails
            // after it answers as the checks before the body do. A body that
            // finished answers its result, so a landed write is reported.
            let message = if body_cancel.load(Ordering::Relaxed) {
                "request cancelled".to_string()
            } else {
                mcp_safe_message(&error)
            };
            ErrorData::internal_error(message, None)
        });
        #[cfg(any(test, feature = "test-hooks"))]
        test_hooks::answered(held, &answer);
        answer
    });
    // The body checks the token before and after resolving the workspace.
    // During tool execution its walks, scans and seed loop read this flag,
    // so a token cancellation must reach it while the body is still running.
    let joined = tokio::select! {
        biased;
        joined = &mut body => joined,
        () = ct.cancelled() => {
            cancel.store(true, Ordering::Relaxed);
            body.await
        }
    };
    let result =
        joined.map_err(|e| ErrorData::internal_error(format!("tool task failed: {e}"), None))??;
    serde_json::to_string(&result)
        .map_err(|e| ErrorData::internal_error(format!("serialize result: {e}"), None))
}

// The blocking task outlives a dropped handler, including during runtime
// shutdown. Keep its cancellation tied to the request future's lifetime.
struct CancelToolOnDrop(Arc<AtomicBool>);

impl Drop for CancelToolOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A decoded `read_file` or `write_file` call for a hosted server's adapter.
enum HostedCall {
    Read {
        path: String,
        offset: u64,
        expected_base: Option<HostedBase>,
    },
    Write {
        path: String,
        content: String,
        expected_base: Option<HostedBase>,
        expected_mtime_ns: Option<i64>,
    },
}

/// An adapter's result, with the request fields its answer echoes.
enum Settled {
    Page {
        path: String,
        offset: u64,
        expected_base: Option<HostedBase>,
        page: HostedPage,
    },
    Written {
        path: String,
        bytes_written: u64,
        written: HostedWritten,
    },
}

const STALE_BASE_MESSAGE: &str =
    "stale base: the file changed; re-read from offset 0 before retrying";
const PATH_BUSY_MESSAGE: &str = "path busy: retry shortly";
const WRITE_UNFLUSHED_MESSAGE: &str =
    "write unflushed: applied, disk publication unconfirmed; do not replay";
const WRITE_UNRECORDED_MESSAGE: &str =
    "write unrecorded: outcome unknown; re-read before any retry";

/// Answer a hosted `read_file` or `write_file` through the server's text adapter.
///
/// The adapter future is polled here, on the request's task, so a hosted call holds no thread of the blocking pool while it waits for admission or settlement. The token arm comes first on every poll: once the token fires, the flag is set before the adapter runs again, so an adapter parked just before issue reads it at its issue point and refuses. Polling the adapter first could let a released adapter read a stale flag and issue after the cancel. The token arm keeps awaiting the same future, so an adapter that already issued settles and its landing is still answered.
async fn run_hosted(
    text: &dyn HostedText,
    call: HostedCall,
    context: RequestContext<RoleServer>,
) -> std::result::Result<String, ErrorData> {
    let ct = context.ct;
    if ct.is_cancelled() {
        return Err(ErrorData::internal_error("request cancelled", None));
    }
    if let HostedCall::Write { content, .. } = &call {
        tools::check_write_cap(content)
            .map_err(|error| ErrorData::internal_error(mcp_safe_message(&error), None))?;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    // Building the adapter future issues nothing; the request fields its answer echoes ride along with its result.
    let mut fut: HostedFuture<'_, Settled> = match call {
        HostedCall::Read {
            path,
            offset,
            expected_base,
        } => {
            let read = text.read(
                path.clone(),
                offset,
                expected_base.clone(),
                Arc::clone(&cancel),
            );
            Box::pin(async move {
                read.await.map(|page| Settled::Page {
                    path,
                    offset,
                    expected_base,
                    page,
                })
            })
        }
        HostedCall::Write {
            path,
            content,
            expected_base,
            expected_mtime_ns,
        } => {
            let bytes_written = content.len() as u64;
            let write = text.write(
                path.clone(),
                content,
                expected_base,
                expected_mtime_ns,
                Arc::clone(&cancel),
            );
            Box::pin(async move {
                write.await.map(|written| Settled::Written {
                    path,
                    bytes_written,
                    written,
                })
            })
        }
    };
    // Declared after the adapter future, so a dropped request sets the flag before that future drops.
    let _cancel_on_drop = CancelToolOnDrop(Arc::clone(&cancel));
    let settled = tokio::select! {
        biased;
        () = ct.cancelled() => {
            cancel.store(true, Ordering::Relaxed);
            fut.await
        }
        r = &mut fut => r,
    };
    let answer = match settled {
        Ok(Settled::Page {
            path,
            offset,
            expected_base,
            page,
        }) => hosted_page_answer(path, offset, expected_base, page)?,
        Ok(Settled::Written {
            path,
            bytes_written,
            written,
        }) => hosted_written_answer(path, bytes_written, written)?,
        Err(error) => return Err(hosted_error(error, &cancel)),
    };
    serde_json::to_string(&answer)
        .map_err(|e| ErrorData::internal_error(format!("serialize result: {e}"), None))
}

/// Check a hosted page and answer it as `read_file` answers a disk page, plus its base.
fn hosted_page_answer(
    path: String,
    offset: u64,
    expected_base: Option<HostedBase>,
    page: HostedPage,
) -> std::result::Result<serde_json::Value, ErrorData> {
    let HostedPage {
        content,
        size,
        mtime_ns,
        base,
    } = page;
    // A page past the cap or a base chan-server could not have minted is an adapter fault, answered as one without echoing either.
    if content.len() > tools::READ_FILE_CAP_BYTES
        || base.as_ref().is_some_and(|base| base.check().is_err())
    {
        return Err(ErrorData::internal_error(
            "workspace operation failed",
            None,
        ));
    }
    // Whole-value equality: a page of another version, another history or another checkpoint is stale, and so is a page with no base at all.
    if expected_base.is_some() && base != expected_base {
        return Err(stale_base_error(base));
    }
    let mtime_ns = proved_mtime_ns(mtime_ns, base.as_ref());
    answer_value(&tools::ReadFileAnswer::page(
        path, offset, content, size, mtime_ns, base,
    ))
}

/// Answer a hosted write that applied.
fn hosted_written_answer(
    path: String,
    bytes_written: u64,
    written: HostedWritten,
) -> std::result::Result<serde_json::Value, ErrorData> {
    let HostedWritten {
        mtime_ns,
        applied_base,
    } = written;
    // The write applied, so a base chan-server could not have minted drops only the evidence, with the time it would have backed, and the answer stays a success.
    let (mtime_ns, applied_base) = match applied_base {
        Some(base) if base.check().is_err() => (None, None),
        applied_base => (
            proved_mtime_ns(mtime_ns, applied_base.as_ref()),
            applied_base,
        ),
    };
    answer_value(&tools::WriteFileAnswer {
        path,
        bytes_written,
        mtime_ns,
        applied_base,
    })
}

/// The adapter's time where nothing here refutes it. chan-llm can veto a time but never prove one: a negative time is dropped, and beside a base a time stands only where the base's checkpoint holds the base's own version at that same time.
fn proved_mtime_ns(mtime_ns: Option<i64>, base: Option<&HostedBase>) -> Option<i64> {
    let mtime_ns = mtime_ns.filter(|mtime_ns| *mtime_ns >= 0)?;
    let Some(base) = base else {
        return Some(mtime_ns);
    };
    let proved = base.checkpoint.as_ref().is_some_and(|checkpoint| {
        checkpoint.version == Some(base.version)
            && checkpoint.mtime_ns.as_deref() == Some(mtime_ns.to_string().as_str())
    });
    proved.then_some(mtime_ns)
}

fn answer_value(
    answer: &impl serde::Serialize,
) -> std::result::Result<serde_json::Value, ErrorData> {
    serde_json::to_value(answer)
        .map_err(|e| ErrorData::internal_error(format!("serialize result: {e}"), None))
}

/// A base for an error's data: the base itself when it passes the lineage checks, else null. The checks refuse a path that is not a canonical workspace key (absolute, drive, backslash-root, dot and empty-segment spellings) and an epoch, version or checkpoint out of form; they cannot tell a canonical key from other text the adapter put in its place, so a path that names the held document stays the adapter's obligation.
fn checked_base(base: Option<HostedBase>) -> serde_json::Value {
    base.filter(|base| base.check().is_ok())
        .and_then(|base| serde_json::to_value(base).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn stale_base_error(current_base: Option<HostedBase>) -> ErrorData {
    ErrorData::internal_error(
        STALE_BASE_MESSAGE,
        Some(serde_json::json!({
            "code": "stale_base",
            "current_base": checked_base(current_base),
        })),
    )
}

/// Translate an adapter error. Every answer is -32603: the four typed outcomes carry `data.code` for a client to branch on and pass through a cancelled request, since each states what happened; the rest carry no data.
fn hosted_error(error: HostedTextError, cancel: &AtomicBool) -> ErrorData {
    match error {
        HostedTextError::Stale { current_base } => stale_base_error(current_base),
        HostedTextError::Busy => ErrorData::internal_error(
            PATH_BUSY_MESSAGE,
            Some(serde_json::json!({"code": "path_busy"})),
        ),
        // A drawing's write, or one whose base fails the checks, answers null: the application is still known, and null never invites a replay.
        HostedTextError::Unflushed { applied_base } => ErrorData::internal_error(
            WRITE_UNFLUSHED_MESSAGE,
            Some(serde_json::json!({
                "code": "write_unflushed",
                "applied_base": checked_base(applied_base),
            })),
        ),
        HostedTextError::Unrecorded => ErrorData::internal_error(
            WRITE_UNRECORDED_MESSAGE,
            Some(serde_json::json!({"code": "write_unrecorded"})),
        ),
        HostedTextError::Cancelled => ErrorData::internal_error("request cancelled", None),
        HostedTextError::Closed => ErrorData::internal_error("workspace is closed", None),
        HostedTextError::Other(error) => {
            let message = if cancel.load(Ordering::Relaxed) {
                "request cancelled".to_string()
            } else {
                hosted_safe_message(&error)
            };
            ErrorData::internal_error(message, None)
        }
    }
}

/// Carry a decoded `expected_base` into a standalone tool's arguments, where `tools::execute` refuses it.
fn forward_expected_base(base: HostedBase) -> std::result::Result<serde_json::Value, ErrorData> {
    serde_json::to_value(base)
        .map_err(|e| ErrorData::internal_error(format!("serialize expected_base: {e}"), None))
}

async fn read_media_content(
    workspace_for: Arc<WorkspaceResolver>,
    path: String,
    max_media_bytes: u64,
    context: RequestContext<RoleServer>,
) -> std::result::Result<Content, ErrorData> {
    let ct = context.ct;
    if ct.is_cancelled() {
        return Err(ErrorData::internal_error("request cancelled", None));
    }
    let workspace = tokio::select! {
        biased;
        () = ct.cancelled() => return Err(ErrorData::internal_error("request cancelled", None)),
        workspace = workspace_for() => workspace,
    }
    .ok_or_else(|| ErrorData::internal_error("workspace is closed", None))?;
    tokio::task::spawn_blocking(move || {
        if ct.is_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        read_media_content_sync(&ToolContext::new(workspace), path, max_media_bytes)
    })
    .await
    .map_err(|e| ErrorData::internal_error(format!("read_media task failed: {e}"), None))?
}

fn read_media_content_sync(
    ctx: &ToolContext,
    path: String,
    max_media_bytes: u64,
) -> std::result::Result<Content, ErrorData> {
    let kind = media_kind_for_path(&path).ok_or_else(|| {
        ErrorData::invalid_params(
            "path refused: unsupported media extension (expected png/jpg/jpeg/gif/webp/svg/avif/pdf)"
                .to_string(),
            None,
        )
    })?;
    let read_error = |e: chan_workspace::ChanError| {
        ErrorData::internal_error(mcp_safe_message(&LlmError::from(e)), None)
    };
    // The size comes from the open handle's stat, so a file over the cap is
    // refused before a byte of it is read. The reader's window is frozen at
    // that size: bytes the file gains after the open are not read, and a
    // file that shrinks under the read is an error.
    let reader = ctx
        .workspace
        .read_bytes_bounded(&path)
        .map_err(read_error)?;
    let size = reader.stat().size;
    if size > max_media_bytes {
        return Err(ErrorData::invalid_params(
            format!("media too large: {size} bytes exceeds {max_media_bytes} byte cap"),
            None,
        ));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    for chunk in reader {
        bytes.extend_from_slice(&chunk.map_err(read_error)?);
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    match kind {
        MediaKind::Image(mime) => Ok(Content::image(b64, mime)),
        MediaKind::Pdf => Ok(Content::resource(
            ResourceContents::blob(b64, media_resource_uri(&path))
                .with_mime_type("application/pdf"),
        )),
    }
}

fn media_resource_uri(path: &str) -> String {
    format!("chan://media/{}", percent_encode_path(path))
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Build an MCP-safe error message for `err`. Strips host paths and
/// chan-workspace Display details that aren't relevant to the model
/// while preserving the kind and any model-actionable numbers
/// (sizes, mtimes, limits).
fn mcp_safe_message(err: &LlmError) -> String {
    match err {
        // These variants carry only numbers and a kind name, so their own
        // Display is already safe to forward.
        LlmError::WriteConflict { .. }
        | LlmError::WriteTooLarge { .. }
        | LlmError::ListingTooLarge { .. } => err.to_string(),
        LlmError::PathRefused(_) => {
            // The chan-workspace Display may carry an absolute path
            // (SpecialFile.path, SymlinkEscape); flatten to the
            // category. The model knows which call it issued; the
            // category is enough to recover.
            "path refused: not editable, not a regular file, or escapes workspace root".to_string()
        }
        LlmError::Core(_) => {
            // chan-workspace errors that didn't get a typed passthrough
            // (WorkspaceLocked, WorkspaceAlreadyOpen, Trash*, Search, Graph,
            // Watch, ConfigDecode, Io). Several include paths or
            // host-specific detail; surface the category only.
            "workspace operation failed".to_string()
        }
        LlmError::Io(_) => "i/o error".to_string(),
        LlmError::Tool(msg) => format!("tool error: {msg}"),
        LlmError::Mcp(_) => "mcp error".to_string(),
    }
}

/// `mcp_safe_message` for an error a hosted adapter built. `Tool` and `WriteTooLarge` carry free text there (a message, a kind name) that could name a host path, so they answer fixed text and numbers only; every other variant already does.
fn hosted_safe_message(err: &LlmError) -> String {
    match err {
        LlmError::Tool(_) => "tool error: request refused".to_string(),
        LlmError::WriteTooLarge { size, limit, .. } => {
            format!("write too large: {size} bytes exceeds {limit} byte cap")
        }
        other => mcp_safe_message(other),
    }
}

/// Test-only seams into a running tool body, compiled for this crate's tests
/// and for downstream test builds that enable the `test-hooks` feature.
/// Production builds compile none of it.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub mod test_hooks {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc, Mutex};

    use chan_workspace::Workspace;
    use rmcp::ErrorData;
    use tokio::sync::oneshot;

    struct Armed {
        root: PathBuf,
        entered: oneshot::Sender<Arc<AtomicBool>>,
        release: mpsc::Receiver<()>,
        answered: oneshot::Sender<Result<(), String>>,
    }

    static ARMED: Mutex<Vec<Armed>> = Mutex::new(Vec::new());

    /// Holds the next JSON tool body against one workspace root after its
    /// request's cancellation checks, before the tool runs, and reports what
    /// the body answered. Dropping the hold lets a held body run.
    pub struct ToolHold {
        entered: Option<oneshot::Receiver<Arc<AtomicBool>>>,
        release: mpsc::Sender<()>,
        answered: Option<oneshot::Receiver<Result<(), String>>>,
    }

    /// Arm a hold for the next tool body that resolves the workspace at `root`.
    pub fn arm_tool_hold(root: PathBuf) -> ToolHold {
        let (entered, entered_rx) = oneshot::channel();
        let (release_tx, release) = mpsc::channel();
        let (answered, answered_rx) = oneshot::channel();
        ARMED.lock().unwrap().push(Armed {
            root,
            entered,
            release,
            answered,
        });
        ToolHold {
            entered: Some(entered_rx),
            release: release_tx,
            answered: Some(answered_rx),
        }
    }

    impl ToolHold {
        /// Wait until the body is held, and return the flag its tool reads.
        pub async fn entered(&mut self) -> Arc<AtomicBool> {
            let entered = self.entered.take().expect("a hold is entered once");
            entered.await.expect("the held tool body went away")
        }

        /// Let the held body run.
        pub fn release(&self) {
            let _ = self.release.send(());
        }

        /// Wait for the body's answer: `Ok` for a result, or its error's message.
        pub async fn answered(&mut self) -> Result<(), String> {
            let answered = self.answered.take().expect("a hold answers once");
            answered.await.expect("the held tool body did not answer")
        }
    }

    pub(crate) struct Held(oneshot::Sender<Result<(), String>>);

    pub(crate) fn hold_tool(workspace: &Workspace, cancel: &Arc<AtomicBool>) -> Option<Held> {
        let armed = {
            let mut armed = ARMED.lock().unwrap();
            let index = armed
                .iter()
                .position(|armed| armed.root == workspace.root())?;
            armed.swap_remove(index)
        };
        let _ = armed.entered.send(Arc::clone(cancel));
        // Returns on a release, or when the test drops its hold.
        let _ = armed.release.recv();
        Some(Held(armed.answered))
    }

    pub(crate) fn answered<T>(held: Option<Held>, answer: &Result<T, ErrorData>) {
        if let Some(Held(answered)) = held {
            let _ = answered.send(
                answer
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| error.message.to_string()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::HostedCheckpoint;
    use chan_workspace::Library;
    use serde_json::{json, Value};
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};

    const GATED_PATH: &str = "__mcp_test_dispatch_gate__.md";
    struct ToolGate {
        entered: tokio::sync::oneshot::Sender<()>,
        release: Arc<tokio::sync::Semaphore>,
    }
    static TOOL_GATE: std::sync::Mutex<Option<ToolGate>> = std::sync::Mutex::new(None);
    const CANCELLED_GATED_PATH: &str = "__mcp_test_cancel_gate__.md";
    static CANCELLED_TOOL_GATE: std::sync::Mutex<Option<ToolGate>> = std::sync::Mutex::new(None);

    pub(super) async fn gate_tool(args: &serde_json::Value) {
        let slot = match args["path"].as_str() {
            Some(GATED_PATH) => &TOOL_GATE,
            Some(CANCELLED_GATED_PATH) => &CANCELLED_TOOL_GATE,
            _ => return,
        };
        let gate = slot.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), gate.release.acquire())
                .await
                .expect("dispatched tool gate was not released")
                .unwrap()
                .forget();
        }
    }

    async fn write_rpc<W: AsyncWrite + Unpin>(writer: &mut W, value: serde_json::Value) {
        writer
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn read_rpc<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> serde_json::Value {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    }

    async fn initialize<R, W>(reader: &mut R, writer: &mut W)
    where
        R: tokio::io::AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        write_rpc(
            writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                    "clientInfo": {"name": "lifetime-test", "version": "0"}}
            }),
        )
        .await;
        assert_eq!(
            read_rpc(reader).await["result"]["serverInfo"]["name"],
            "chan"
        );
        write_rpc(
            writer,
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        write_rpc(
            writer,
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        )
        .await;
        assert_eq!(read_rpc(reader).await["id"], 2);
    }

    async fn assert_workspace_released(
        weak: &std::sync::Weak<Workspace>,
        lock_dir: &std::path::Path,
    ) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while weak.strong_count() != 0 || !chan_workspace::lock::is_free(lock_dir) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("MCP retains {} workspace handles", weak.strong_count()));
    }

    #[tokio::test]
    async fn mcp_call_waits_for_the_replacement_workspace() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let cfg = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text("generation.md", "original").unwrap();
            workspace.stop_open_recovery();
            let weak = Arc::downgrade(&workspace);
            let cell = Arc::new(tokio::sync::RwLock::new(Some(workspace)));
            let resolving_cell = cell.clone();
            let (entered, entry) = tokio::sync::oneshot::channel();
            let probe = Arc::new(std::sync::Mutex::new(None));
            let resolving_probe = probe.clone();
            let server = Server::from_async_resolver(move || {
                if let Some(entered) = resolving_probe.lock().unwrap().take() {
                    let entered: tokio::sync::oneshot::Sender<()> = entered;
                    entered.send(()).unwrap();
                }
                let cell = Arc::clone(&resolving_cell);
                async move { cell.read().await.clone() }
            });
            *probe.lock().unwrap() = Some(entered);
            let (client, peer) = tokio::io::duplex(4096);
            let (read, write) = tokio::io::split(peer);
            let session = tokio::spawn(server.serve_io(read, write));
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            initialize(&mut read, &mut write).await;
            let (locked, lock_ready) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let swapping_root = root.path().to_path_buf();
            let swapping = tokio::task::spawn_blocking(move || {
                let mut guard = cell.blocking_write();
                locked.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(3)).unwrap();
                drop(guard.take());
                let replacement = library.open_workspace(&swapping_root).unwrap();
                replacement
                    .write_text("generation.md", "replacement")
                    .unwrap();
                *guard = Some(replacement);
            });
            lock_ready.await.unwrap();
            let strong_count = weak.strong_count();
            let weak_count = weak.weak_count();
            assert_eq!(strong_count, 1);
            write_rpc(
                &mut write,
                serde_json::json!({"jsonrpc": "2.0", "id": 3,
                "method": "tools/call", "params": {"name": "read_file",
                "arguments": {"path": "generation.md"}}}),
            )
            .await;
            tokio::select! {
                entered = entry => entered.unwrap(),
                reply = read_rpc(&mut read) => panic!("tool bypassed the workspace cell: {reply}"),
            }
            assert_eq!(weak.strong_count(), strong_count);
            assert_eq!(weak.weak_count(), weak_count);
            let mut waiting = Box::pin(read_rpc(&mut read));
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(waiting.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            drop(waiting);
            release.send(()).unwrap();
            swapping.await.unwrap();
            let reply = read_rpc(&mut read).await;
            let value: serde_json::Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(value["content"], "replacement");
            session.abort();
            assert!(session.await.unwrap_err().is_cancelled());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mcp_cancelled_request_does_not_resolve_or_write() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let cfg = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text(CANCELLED_GATED_PATH, "unchanged").unwrap();
            workspace.stop_open_recovery();
            let weak = Arc::downgrade(&workspace);
            let resolutions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let observed = resolutions.clone();
            let server = Server::from_resolver(move || {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                weak.upgrade()
            });
            resolutions.store(0, std::sync::atomic::Ordering::SeqCst);
            let (client, peer) = tokio::io::duplex(4096);
            let (read, write) = tokio::io::split(peer);
            let session = tokio::spawn(server.serve_io(read, write));
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            initialize(&mut read, &mut write).await;
            let (entered, entry) = tokio::sync::oneshot::channel();
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            assert!(CANCELLED_TOOL_GATE.lock().unwrap().replace(ToolGate { entered, release: release.clone() }).is_none());
            write_rpc(&mut write, serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "write_file", "arguments": {"path": CANCELLED_GATED_PATH, "content": "must not land"}}})).await;
            entry.await.unwrap();
            write_rpc(&mut write, serde_json::json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": 3, "reason": "test cancellation"}})).await;
            write_rpc(&mut write, serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "ping"})).await;
            assert_eq!(read_rpc(&mut read).await["id"], 4);
            release.add_permits(1);
            let reply = read_rpc(&mut read).await;
            assert_eq!(reply["error"]["message"], "request cancelled");
            assert_eq!(resolutions.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(workspace.read_text(CANCELLED_GATED_PATH).unwrap(), "unchanged");
            session.abort();
            assert!(session.await.unwrap_err().is_cancelled());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn mcp_dispatched_request_releases_workspace_after_session_abort() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let cfg = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text(GATED_PATH, "unchanged").unwrap();
            let weak = Arc::downgrade(&workspace);
            let lock_dir = workspace.paths().lock.clone();
            let server = weak_server(weak.clone());
            let (client, peer) = tokio::io::duplex(4096);
            let (read, write) = tokio::io::split(peer);
            let session = tokio::spawn(server.serve_io(read, write));
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            initialize(&mut read, &mut write).await;
            let (entered, entry) = tokio::sync::oneshot::channel();
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            assert!(TOOL_GATE.lock().unwrap().replace(ToolGate { entered, release: release.clone() }).is_none());
            write_rpc(&mut write, serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "write_file", "arguments": {"path": GATED_PATH, "content": "must not land"}}})).await;
            entry.await.unwrap();
            session.abort();
            assert!(session.await.unwrap_err().is_cancelled());
            drop(workspace);
            assert_workspace_released(&weak, &lock_dir).await;
            release.add_permits(1);
            // Keep the reopened owner live: the stale request must not acquire it.
            let reopened = library.open_workspace(root.path()).unwrap();
            let mut line = String::new();
            if read.read_line(&mut line).await.unwrap() != 0 {
                let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert!(reply.get("error").is_some(), "cancelled request succeeded: {reply}");
            }
            assert_eq!(reopened.read_text(GATED_PATH).unwrap(), "unchanged");
        }).await.unwrap();
    }

    #[tokio::test]
    async fn mcp_call_after_workspace_drop_answers_workspace_closed() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let cfg = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace.write_text("kept.md", "unchanged").unwrap();
            let server = weak_server(Arc::downgrade(&workspace));
            drop(workspace);
            let (client, peer) = tokio::io::duplex(4096);
            let (read, write) = tokio::io::split(peer);
            let session = tokio::spawn(server.serve_io(read, write));
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            initialize(&mut read, &mut write).await;
            for (id, name, arguments) in [
                (
                    3,
                    "write_file",
                    serde_json::json!({"path": "kept.md", "content": "must not land"}),
                ),
                (4, "read_media", serde_json::json!({"path": "image.png"})),
            ] {
                write_rpc(
                    &mut write,
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}}),
                )
                .await;
                let reply = read_rpc(&mut read).await;
                assert_eq!(reply["error"]["message"], "workspace is closed", "{reply}");
            }
            let reopened = library.open_workspace(root.path()).unwrap();
            assert_eq!(reopened.read_text("kept.md").unwrap(), "unchanged");
            session.abort();
            assert!(session.await.unwrap_err().is_cancelled());
        })
        .await
        .unwrap();
    }

    struct StalledWriter<W> {
        inner: W,
        stalled: Option<tokio::sync::oneshot::Sender<()>>,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for StalledWriter<W> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let result = std::pin::Pin::new(&mut self.inner).poll_write(cx, bytes);
            if result.is_pending() && self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(stalled) = self.stalled.take() {
                    stalled.send(()).unwrap();
                }
            }
            result
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn mcp_stalled_reader_does_not_pin_the_workspace() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let cfg = TempDir::new().unwrap();
            let root = TempDir::new().unwrap();
            let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
            library.register_workspace(root.path()).unwrap();
            let workspace = library.open_workspace(root.path()).unwrap();
            workspace
                .write_text("large.md", &"x".repeat(32 * 1024))
                .unwrap();
            let weak = Arc::downgrade(&workspace);
            let lock_dir = workspace.paths().lock.clone();
            let server = weak_server(weak.clone());
            let (client, peer) = tokio::io::duplex(1024);
            let (read, write) = tokio::io::split(peer);
            let (stalled, pending) = tokio::sync::oneshot::channel();
            let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let session = tokio::spawn(server.serve_io(
                read,
                StalledWriter {
                    inner: write,
                    stalled: Some(stalled),
                    armed: armed.clone(),
                },
            ));
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            initialize(&mut read, &mut write).await;
            armed.store(true, std::sync::atomic::Ordering::SeqCst);
            write_rpc(
                &mut write,
                serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "large.md"}}}),
            )
            .await;
            pending.await.unwrap();
            session.abort();
            assert!(session.await.unwrap_err().is_cancelled());
            drop(workspace);
            assert_workspace_released(&weak, &lock_dir).await;
            let _reopened = library.open_workspace(root.path()).unwrap();
            drop(read);
            drop(write);
        })
        .await
        .unwrap();
    }

    /// Pin the inlined `#[tool(description = ...)]` literals to the
    /// canonical `prompts::*_DESC` constants. rmcp-macros 1.6 won't
    /// accept const paths in the attribute (darling parses
    /// description as Lit::Str), so the strings are duplicated; this
    /// test breaks the build if the two copies drift.
    #[test]
    fn mcp_descriptions_match_prompts() {
        let read = Server::read_file_tool_attr();
        assert_eq!(
            read.description.as_deref(),
            Some(crate::prompts::READ_FILE_DESC)
        );
        assert!(
            serde_json::Value::Object((*read.input_schema).clone())["properties"]["offset"]
                .is_object()
        );
        let write = Server::write_file_tool_attr();
        assert_eq!(
            write.description.as_deref(),
            Some(crate::prompts::WRITE_FILE_DESC)
        );
        let list = Server::list_files_tool_attr();
        assert_eq!(
            list.description.as_deref(),
            Some(crate::prompts::LIST_FILES_DESC)
        );
        let resolve = Server::resolve_path_tool_attr();
        assert_eq!(
            resolve.description.as_deref(),
            Some(crate::prompts::RESOLVE_PATH_DESC)
        );
        let search = Server::workspace_search_tool_attr();
        assert_eq!(
            search.description.as_deref(),
            Some(crate::prompts::WORKSPACE_SEARCH_DESC)
        );
        let standard = tools::standard_tool_schemas()
            .into_iter()
            .find(|schema| schema.name == "workspace_search")
            .expect("workspace_search standard schema");
        assert_eq!(
            serde_json::Value::Object((*search.input_schema).clone()),
            standard.parameters
        );
        let image = Server::read_media_tool_attr();
        assert_eq!(
            image.description.as_deref(),
            Some(crate::prompts::READ_MEDIA_DESC)
        );
        let report = Server::repo_report_tool_attr();
        assert_eq!(
            report.description.as_deref(),
            Some(crate::prompts::REPO_REPORT_DESC)
        );

        // The text tools tell a model what a hosted server answers, so their
        // wording is pinned here as well as kept equal to the attributes.
        const READ_FILE_TEXT: &str = "\
Read the UTF-8 content of a file in the active workspace. The path is \
POSIX-style in chan's public namespace. Returns { path, content, size } \
plus `mtime_ns` when the server knows the file's time. Pass optional \
`offset` as a byte position at a UTF-8 character boundary to read a \
later page. Each page reads at most 256 KiB, cut back to a character \
boundary. `size` and `offset` count bytes of the whole text served: the \
file on disk, a drawing's serialized scene view, or, for a document open \
on a hosted chan server, its current text with LF line endings, which \
can differ from the disk bytes. When bytes follow, the response includes \
`truncated: true`, `next_offset` for the next call, and a `note` about \
the cap. An offset inside a character errors and names its first byte; \
an offset at or past the end returns empty content with the current \
size. Pass `mtime_ns` back on `write_file` as `expected_mtime_ns` to \
detect concurrent edits. A hosted chan server omits `mtime_ns` unless it \
can prove the file on disk holds the served text, as it cannot while a \
document has unsaved or conflicted edits, and adds `base` to a page of a \
document; pass `base` back as `expected_base` for later pages and on \
write_file. Drawings and files outside chan's documents carry no `base`. \
Standalone servers refuse `expected_base`.";
        const WRITE_FILE_TEXT: &str = "\
Replace the content of a file in the active workspace (creates the \
parent directory if needed). The path is POSIX-style in chan's public \
namespace and must be classified by chan-workspace as editable UTF-8 \
text (.md, .txt, source and config text such as .rs or .json, or known \
text basenames like Makefile). Content over 2 MiB is refused for both \
new and existing files. Pass `expected_mtime_ns` (from your earlier \
read_file response) to make the write a compare-and-swap; on conflict \
the call errors and you can re-read before retrying. Writes apply \
immediately. When a request touches multiple files or looks destructive, \
present a numbered plan and wait for the user's confirmation before any \
write_file call. On a hosted chan server pass a document page's `base` \
as `expected_base`: the write applies only while that base is current. A \
document write's answer can carry `applied_base`, plus `mtime_ns` when \
the server can prove the file on disk holds the written text. The four \
typed errors carry `data.code`: `stale_base` (re-read from offset 0), \
`path_busy` (retry shortly), `write_unflushed` (applied but not \
confirmed on disk; do not replay), `write_unrecorded` (outcome unknown; \
re-read before any retry); other tool failures carry no `data` and \
parameter errors retain -32602. Standalone servers refuse \
`expected_base`.";
        const READ_BASE_DOC: &str = "Hosted chan servers only: the `base` of an earlier page of this path, to read a later page of the same version. Standalone servers refuse it.";
        const WRITE_BASE_DOC: &str = "Hosted chan servers only: the `base` from your last read_file of this path; the write applies only while it is current. Standalone servers refuse it.";
        assert_eq!(crate::prompts::READ_FILE_DESC, READ_FILE_TEXT);
        assert_eq!(crate::prompts::WRITE_FILE_DESC, WRITE_FILE_TEXT);

        let standard = |name: &str| {
            tools::standard_tool_schemas()
                .into_iter()
                .find(|schema| schema.name == name)
                .unwrap_or_else(|| panic!("{name} standard schema"))
                .parameters
        };
        for (tool, mcp, standard, keys, required, doc) in [
            (
                "read_file",
                Value::Object((*read.input_schema).clone()),
                standard("read_file"),
                &["path", "offset", "expected_base"][..],
                &["path"][..],
                READ_BASE_DOC,
            ),
            (
                "write_file",
                Value::Object((*write.input_schema).clone()),
                standard("write_file"),
                &["path", "content", "expected_mtime_ns", "expected_base"][..],
                &["path", "content"][..],
                WRITE_BASE_DOC,
            ),
        ] {
            for (surface, schema) in [("mcp", &mcp), ("standard", &standard)] {
                let what = format!("{surface} {tool}");
                assert_eq!(
                    member_names(&schema["properties"]),
                    keys.iter().copied().collect::<BTreeSet<_>>(),
                    "{what}"
                );
                assert_eq!(
                    required_names(schema),
                    required.iter().copied().collect::<BTreeSet<_>>(),
                    "{what}"
                );
                let property = &schema["properties"]["expected_base"];
                assert_eq!(property["description"], doc, "{what}");
                assert_base_schema(schema, property, &what);
            }
            // A standard schema is one parameters object with no `$defs`, so
            // nothing in it may point into one.
            assert!(!holds_a_ref(&standard), "standard {tool}: {standard}");
        }
    }

    /// The schema a property describes: the non-null branch of a nullable
    /// `anyOf`, through a `$ref` into the root's local `$defs`.
    fn schema_node<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
        let schema = match schema.get("anyOf").and_then(Value::as_array) {
            Some(branches) => branches
                .iter()
                .find(|branch| branch.get("type") != Some(&json!("null")))
                .unwrap_or_else(|| panic!("no non-null branch: {schema}")),
            None => schema,
        };
        match schema.get("$ref").and_then(Value::as_str) {
            Some(reference) => {
                let name = reference
                    .strip_prefix("#/$defs/")
                    .unwrap_or_else(|| panic!("a reference outside the local $defs: {reference}"));
                root["$defs"]
                    .get(name)
                    .unwrap_or_else(|| panic!("no $defs entry for {reference}"))
            }
            None => schema,
        }
    }

    fn schema_types(schema: &Value) -> BTreeSet<&str> {
        match &schema["type"] {
            Value::String(name) => BTreeSet::from([name.as_str()]),
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => BTreeSet::new(),
        }
    }

    fn schema_allows_null(schema: &Value) -> bool {
        schema_types(schema).contains("null")
            || schema["anyOf"]
                .as_array()
                .is_some_and(|branches| branches.iter().any(|branch| branch["type"] == "null"))
    }

    fn member_names(object: &Value) -> BTreeSet<&str> {
        object
            .as_object()
            .unwrap_or_else(|| panic!("not an object: {object}"))
            .keys()
            .map(String::as_str)
            .collect()
    }

    fn required_names(schema: &Value) -> BTreeSet<&str> {
        schema["required"]
            .as_array()
            .unwrap_or_else(|| panic!("no required list: {schema}"))
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect()
    }

    fn holds_a_ref(value: &Value) -> bool {
        match value {
            Value::Object(members) => {
                members.contains_key("$ref") || members.values().any(holds_a_ref)
            }
            Value::Array(items) => items.iter().any(holds_a_ref),
            _ => false,
        }
    }

    /// An `expected_base` property describes the base's wire rules: a closed
    /// object at both levels, its required members, the epoch and hash
    /// patterns, and the largest integer a JSON reader keeps exact as the
    /// bound of each version and the size.
    fn assert_base_schema(root: &Value, property: &Value, what: &str) {
        let max_safe = json!(9_007_199_254_740_991_u64);
        assert!(schema_allows_null(property), "{what}: {property}");
        let base = schema_node(root, property);
        assert!(schema_types(base).contains("object"), "{what}: {base}");
        assert_eq!(base["additionalProperties"], json!(false), "{what}: {base}");
        assert_eq!(
            member_names(&base["properties"]),
            BTreeSet::from(["path", "epoch", "version", "checkpoint"]),
            "{what}"
        );
        assert_eq!(
            required_names(base),
            BTreeSet::from(["path", "epoch", "version"]),
            "{what}"
        );
        let members = &base["properties"];
        assert_eq!(schema_types(&members["path"]), BTreeSet::from(["string"]));
        assert_eq!(schema_types(&members["epoch"]), BTreeSet::from(["string"]));
        assert_eq!(members["epoch"]["pattern"], "^[0-9a-f]{32}$", "{what}");
        assert_eq!(
            schema_types(&members["version"]),
            BTreeSet::from(["integer"])
        );
        assert_eq!(members["version"]["maximum"], max_safe, "{what}");
        assert!(schema_allows_null(&members["checkpoint"]), "{what}");
        let checkpoint = schema_node(root, &members["checkpoint"]);
        assert!(
            schema_types(checkpoint).contains("object"),
            "{what}: {checkpoint}"
        );
        assert_eq!(
            checkpoint["additionalProperties"],
            json!(false),
            "{what}: {checkpoint}"
        );
        assert_eq!(
            member_names(&checkpoint["properties"]),
            BTreeSet::from(["version", "mtime_ns", "size", "sha256"]),
            "{what}"
        );
        assert_eq!(
            required_names(checkpoint),
            BTreeSet::from(["size", "sha256"]),
            "{what}"
        );
        let members = &checkpoint["properties"];
        assert_eq!(
            schema_types(&members["version"]),
            BTreeSet::from(["integer", "null"])
        );
        assert_eq!(members["version"]["maximum"], max_safe, "{what}");
        assert_eq!(
            schema_types(&members["mtime_ns"]),
            BTreeSet::from(["string", "null"])
        );
        assert_eq!(schema_types(&members["size"]), BTreeSet::from(["integer"]));
        assert_eq!(members["size"]["maximum"], max_safe, "{what}");
        assert_eq!(schema_types(&members["sha256"]), BTreeSet::from(["string"]));
        assert_eq!(members["sha256"]["pattern"], "^[0-9a-f]{64}$", "{what}");
    }

    fn fixture() -> (TempDir, TempDir, Server) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        let server = Server::new(workspace);
        (cfg, workspace_dir, server)
    }

    fn weak_server(workspace: std::sync::Weak<Workspace>) -> Server {
        Server::from_resolver(move || workspace.upgrade())
    }

    fn request_context() -> RequestContext<RoleServer> {
        struct ContextServer;
        impl ServerHandler for ContextServer {}
        let (_client, peer) = tokio::io::duplex(1);
        let service = rmcp::service::serve_directly(ContextServer, tokio::io::split(peer), None);
        RequestContext::new(
            rmcp::model::NumberOrString::Number(1),
            service.peer().clone(),
        )
    }

    #[tokio::test]
    async fn read_file_dispatches_to_workspace() {
        let (_cfg, root, server) = fixture();
        std::fs::write(root.path().join("a.md"), "hello").unwrap();
        let out = server
            .read_file(
                Parameters(ReadFileParams {
                    path: "a.md".into(),
                    offset: None,
                    expected_base: None,
                }),
                request_context(),
            )
            .await
            .unwrap();
        // tools::execute returns {"path": ..., "content": ...} as JSON;
        // we serialize that to a string for the MCP response.
        assert!(out.contains("hello"), "got: {out}");
    }

    #[tokio::test]
    async fn read_file_offset_survives_the_mcp_wire() {
        let (_cfg, root, server) = fixture();
        std::fs::write(root.path().join("a.md"), "abcdef").unwrap();
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(peer);
        let session = tokio::spawn(server.serve_io(read, write));
        let (read, mut write) = tokio::io::split(client);
        let mut read = BufReader::new(read);
        initialize(&mut read, &mut write).await;
        write_rpc(
            &mut write,
            serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "a.md", "offset": 3}}}),
        )
        .await;
        let reply = read_rpc(&mut read).await;
        let page: serde_json::Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(page["content"], "def");
        session.abort();
    }

    #[test]
    fn read_file_params_name_invalid_offsets() {
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("2"),
            serde_json::Value::Null,
        ] {
            let error = serde_json::from_value::<ReadFileParams>(
                serde_json::json!({"path": "a.md", "offset": invalid}),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("offset"), "{error}");
        }
    }

    #[tokio::test]
    async fn write_file_applies_immediately() {
        let (_cfg, root, server) = fixture();
        let out = server
            .write_file(
                Parameters(WriteFileParams {
                    path: "a.md".into(),
                    content: "hi".into(),
                    expected_mtime_ns: None,
                    expected_base: None,
                }),
                request_context(),
            )
            .await
            .unwrap();
        assert!(out.contains("a.md"), "got: {out}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.md")).unwrap(),
            "hi"
        );
    }

    #[tokio::test]
    async fn read_write_file_accepts_source_config_and_makefile_text() {
        let (_cfg, root, server) = fixture();
        for (path, body) in [
            ("src/lib.rs", "pub fn answer() -> u8 { 42 }\n"),
            ("config.json", "{\"ok\":true}\n"),
            ("Makefile", "all:\n\t@true\n"),
        ] {
            if let Some(parent) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(root.path().join(parent)).unwrap();
            }
            server
                .write_file(
                    Parameters(WriteFileParams {
                        path: path.into(),
                        content: body.into(),
                        expected_mtime_ns: None,
                        expected_base: None,
                    }),
                    request_context(),
                )
                .await
                .unwrap();
            let out = server
                .read_file(
                    Parameters(ReadFileParams {
                        path: path.into(),
                        offset: None,
                        expected_base: None,
                    }),
                    request_context(),
                )
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(value["content"], body);
        }
    }

    #[tokio::test]
    async fn list_files_returns_tree() {
        let (_cfg, root, server) = fixture();
        std::fs::write(root.path().join("a.md"), "x").unwrap();
        let out = server
            .list_files(
                Parameters(ListFilesParams { prefix: None }),
                request_context(),
            )
            .await
            .unwrap();
        assert!(out.contains("a.md"), "got: {out}");
    }

    /// `list_files`, whole and under a prefix, taken while a streamed write
    /// holds its temporary on disk beside its target, leaves the temporary
    /// out. Other dot files stay listed.
    #[tokio::test]
    async fn list_files_omits_an_in_flight_atomic_write_temporary() {
        let (_cfg, root, server) = fixture();
        let workspace = (server.workspace_for)().await.unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join(".chan-note"), "user").unwrap();
        std::fs::write(root.path().join("notes/.hidden"), "user").unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            workspace.write_atomic_stream(
                "notes/upload.bin",
                chan_workspace::AtomicWriteKind::Bytes,
                |sink| {
                    sink.write_chunk(b"partial")?;
                    held_tx.send(()).unwrap();
                    // A panicking test drops the sender, which ends the wait.
                    let _ = release_rx.recv();
                    Ok(())
                },
            )
        });
        held_rx.recv().unwrap();
        let on_disk: Vec<String> = std::fs::read_dir(root.path().join("notes"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            on_disk
                .iter()
                .any(|name| chan_workspace::fs_ops::is_atomic_write_temp_name(name)),
            "the write's temporary is on disk: {on_disk:?}"
        );
        let mut listings = Vec::new();
        for (prefix, expected) in [
            (None, &[".chan-note", "notes", "notes/.hidden"][..]),
            (Some("notes"), &["notes", "notes/.hidden"][..]),
        ] {
            let out = server
                .list_files(
                    Parameters(ListFilesParams {
                        prefix: prefix.map(str::to_owned),
                    }),
                    request_context(),
                )
                .await;
            listings.push((prefix, expected, out));
        }
        release_tx.send(()).unwrap();
        writer.join().unwrap().unwrap();

        for (prefix, expected, out) in listings {
            let out = out.unwrap();
            let body: serde_json::Value = serde_json::from_str(&out).unwrap();
            let paths: Vec<&str> = body["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["path"].as_str().unwrap())
                .collect();
            assert!(
                !paths.iter().any(|path| path
                    .split('/')
                    .any(chan_workspace::fs_ops::is_atomic_write_temp_name)),
                "{prefix:?} lists the temporary: {paths:?}"
            );
            for name in expected {
                assert!(paths.contains(name), "{prefix:?} misses {name}: {paths:?}");
            }
        }
    }

    #[tokio::test]
    async fn resolve_path_keeps_sidecar_drafts_out_of_user_root() {
        let (_cfg, root, server) = fixture();
        let workspace = (server.workspace_for)().await.unwrap();
        workspace.create_draft_dir("untitled-1").unwrap();
        let id = workspace.draft_id("untitled-1").unwrap();
        workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled-1/draft.md", &id, "# private draft\n")
            .unwrap();
        let draft_dir_rel = "Drafts/untitled-1";

        let out = server
            .resolve_path(
                Parameters(ResolvePathParams {
                    path: draft_dir_rel.to_owned(),
                }),
                request_context(),
            )
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(body["path"], draft_dir_rel);
        assert_eq!(body["virtual"], false);
        assert_eq!(body["exists"], false);
        assert_eq!(body["is_dir"], false);
        assert_eq!(
            body["physical_path"].as_str().unwrap(),
            root.path()
                .canonicalize()
                .unwrap()
                .join(draft_dir_rel)
                .to_string_lossy()
                .into_owned()
        );
        assert_ne!(
            body["physical_path"].as_str().unwrap(),
            workspace.drafts_dir().join("untitled-1").to_string_lossy()
        );

        workspace.write_text("visible.md", "# user file\n").unwrap();
        let out = server
            .list_files(
                Parameters(ListFilesParams { prefix: None }),
                request_context(),
            )
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&out).unwrap();
        let entries = body["entries"].as_array().unwrap();
        assert!(entries.iter().any(|entry| entry["path"] == "visible.md"));
        assert!(entries
            .iter()
            .all(|entry| !entry["path"].as_str().unwrap().contains("untitled-1")));
    }

    #[tokio::test]
    async fn write_file_rejects_non_text_via_chan_workspace() {
        let (_cfg, _root, server) = fixture();
        let err = server
            .write_file(
                Parameters(WriteFileParams {
                    path: "img.png".into(),
                    content: "x".into(),
                    expected_mtime_ns: None,
                    expected_base: None,
                }),
                request_context(),
            )
            .await
            .unwrap_err();
        // chan-workspace's editable-text gate fires; the MCP surface
        // returns the scrubbed kind ("path refused"), not the
        // chan-workspace Display string (which would echo "img.png" /
        // host paths). The model gets the category and recovers.
        assert!(
            err.message.to_lowercase().contains("path refused"),
            "msg={}",
            err.message
        );
    }

    #[tokio::test]
    async fn mcp_error_message_does_not_leak_host_paths() {
        // Trigger a path refusal whose raw chan-workspace Display detail
        // includes "img.png". The MCP message must stay category-only.
        let (_cfg, _root, server) = fixture();
        let err = server
            .write_file(
                Parameters(WriteFileParams {
                    path: "img.png".into(),
                    content: "x".into(),
                    expected_mtime_ns: None,
                    expected_base: None,
                }),
                request_context(),
            )
            .await
            .unwrap_err();
        assert!(
            !err.message.contains("img.png"),
            "leaked path: {}",
            err.message
        );
        assert!(
            !err.message.contains('/'),
            "looks like an absolute path: {}",
            err.message
        );
    }

    #[test]
    fn supported_image_mime_extension_table() {
        assert_eq!(supported_image_mime("a.png"), Some("image/png"));
        assert_eq!(supported_image_mime("a.PNG"), Some("image/png"));
        assert_eq!(supported_image_mime("a.jpg"), Some("image/jpeg"));
        assert_eq!(supported_image_mime("a.jpeg"), Some("image/jpeg"));
        assert_eq!(supported_image_mime("a.webp"), Some("image/webp"));
        assert_eq!(supported_image_mime("a.gif"), Some("image/gif"));
        assert_eq!(supported_image_mime("a.svg"), Some("image/svg+xml"));
        assert_eq!(supported_image_mime("a.avif"), Some("image/avif"));
        assert_eq!(supported_image_mime("a.md"), None);
        assert_eq!(supported_image_mime("a.bmp"), None);
        assert_eq!(supported_image_mime("a"), None);
        assert_eq!(supported_image_mime(""), None);
        assert_eq!(supported_image_mime("a."), None);
    }

    #[tokio::test]
    async fn read_media_returns_base64_image_content() {
        let (_cfg, root, server) = fixture();
        // Minimal valid PNG: the 8-byte signature is enough to
        // verify round-trip; we don't care that it's a parseable
        // image, only that read_media reads the bytes verbatim and
        // hands them to base64 with the right MIME.
        let bytes = b"\x89PNG\r\n\x1a\n";
        std::fs::write(root.path().join("a.png"), bytes).unwrap();
        let content = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "a.png".into(),
                }),
                request_context(),
            )
            .await
            .unwrap();
        let img = content.as_image().expect("expected ImageContent");
        assert_eq!(img.mime_type, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&img.data)
            .unwrap();
        assert_eq!(decoded, bytes);
    }

    #[tokio::test]
    async fn read_media_returns_pdf_blob_resource() {
        let (_cfg, root, server) = fixture();
        let bytes = b"%PDF-1.7\n";
        std::fs::write(root.path().join("docs spec.pdf"), bytes).unwrap();
        let content = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "docs spec.pdf".into(),
                }),
                request_context(),
            )
            .await
            .unwrap();
        let resource = content.as_resource().expect("expected resource content");
        let ResourceContents::BlobResourceContents {
            uri,
            mime_type,
            blob,
            ..
        } = &resource.resource
        else {
            panic!("expected blob resource");
        };
        assert_eq!(uri, "chan://media/docs%20spec.pdf");
        assert_eq!(mime_type.as_deref(), Some("application/pdf"));
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(blob)
            .unwrap();
        assert_eq!(decoded, bytes);
    }

    #[tokio::test]
    async fn read_media_accepts_svg_and_avif_image_class() {
        let (_cfg, root, server) = fixture();
        std::fs::write(root.path().join("icon.svg"), b"<svg/>").unwrap();
        std::fs::write(root.path().join("photo.avif"), b"avif").unwrap();

        let svg = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "icon.svg".into(),
                }),
                request_context(),
            )
            .await
            .unwrap();
        let avif = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "photo.avif".into(),
                }),
                request_context(),
            )
            .await
            .unwrap();

        assert_eq!(svg.as_image().unwrap().mime_type, "image/svg+xml");
        assert_eq!(avif.as_image().unwrap().mime_type, "image/avif");
    }

    #[tokio::test]
    async fn read_media_refuses_unsupported_extension() {
        let (_cfg, root, server) = fixture();
        std::fs::write(root.path().join("a.bmp"), b"BMP").unwrap();
        let err = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "a.bmp".into(),
                }),
                request_context(),
            )
            .await
            .unwrap_err();
        assert!(
            err.message
                .to_lowercase()
                .contains("unsupported media extension"),
            "msg={}",
            err.message
        );
    }

    #[tokio::test]
    async fn read_media_caps_response_size() {
        let (_cfg, root, server_default) = fixture();
        // Override the cap to 4 bytes so a 5-byte file overflows;
        // exercises with_max_media_bytes alongside the cap check.
        let server = server_default.with_max_media_bytes(4);
        std::fs::write(root.path().join("a.png"), b"\x89PNG\r").unwrap();
        let err = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "a.png".into(),
                }),
                request_context(),
            )
            .await
            .unwrap_err();
        assert!(
            err.message.contains("media too large"),
            "msg={}",
            err.message
        );
        // The numeric size and cap stay in the message: the model
        // needs them to pick a smaller file or to surface the cap
        // to the user.
        assert!(err.message.contains("5"), "msg={}", err.message);
        assert!(err.message.contains("4"), "msg={}", err.message);
    }

    #[tokio::test]
    async fn read_media_path_sandbox_error_is_scrubbed() {
        let (_cfg, _root, server) = fixture();
        // Path escape: chan-workspace's path-resolver refuses this; the
        // error surfaces through mcp_safe_message as the scrubbed
        // category, no host filesystem detail.
        let err = server
            .read_media(
                Parameters(ReadMediaParams {
                    path: "../escape.png".into(),
                }),
                request_context(),
            )
            .await
            .unwrap_err();
        assert!(
            err.message.to_lowercase().contains("path refused"),
            "msg={}",
            err.message
        );
        assert!(
            !err.message.contains("escape.png"),
            "leaked path: {}",
            err.message
        );
    }

    #[test]
    fn server_with_max_media_bytes_overrides_default() {
        let (_cfg, _root, server_default) = fixture();
        let server = server_default.with_max_media_bytes(123);
        assert_eq!(server.max_media_bytes, 123);
    }

    #[test]
    fn server_defaults_to_default_media_cap() {
        let (_cfg, _root, server) = fixture();
        assert_eq!(server.max_media_bytes, DEFAULT_MCP_MEDIA_MAX_BYTES);
    }

    #[test]
    fn mcp_error_message_forwards_exact_write_error_texts() {
        // These three variants reach the model through their own Display,
        // whose text lives in the `#[error]` attributes in error.rs. Pin the
        // whole string so an edit there cannot change what the model reads
        // (the kind and the actionable numbers) without failing here.
        assert_eq!(
            mcp_safe_message(&LlmError::WriteConflict {
                current_mtime_ns: Some(123_456_789),
            }),
            "write conflict: file changed on disk (current mtime ns: Some(123456789))",
        );
        assert_eq!(
            mcp_safe_message(&LlmError::WriteConflict {
                current_mtime_ns: None,
            }),
            "write conflict: file changed on disk (current mtime ns: None)",
        );
        assert_eq!(
            mcp_safe_message(&LlmError::WriteTooLarge {
                kind: "text".into(),
                size: 2_000_000,
                limit: 1_048_576,
            }),
            "write too large: 2000000 bytes exceeds 1048576 byte cap for text",
        );
        assert_eq!(
            mcp_safe_message(&LlmError::ListingTooLarge {
                observed: 50_001,
                limit: 50_000,
            }),
            "listing too large: 50001 entries (cap 50000)",
        );
    }

    #[tokio::test]
    async fn framed_content_length_initialize_roundtrips() {
        let (_cfg, _root, server) = fixture();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server_task =
            tokio::spawn(async move { server.serve_io(server_read, server_write).await });

        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "probe", "version": "0"}
            }
        })
        .to_string();
        write_content_length_frame(&mut client_write, init.as_bytes())
            .await
            .unwrap();

        let header = read_frame_header(&mut client_read)
            .await
            .unwrap()
            .expect("response header");
        let len = parse_content_length(&header).unwrap();
        let mut body = vec![0u8; len];
        client_read.read_exact(&mut body).await.unwrap();
        let response: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["serverInfo"]["name"], "chan");

        drop(client_write);
        server_task.abort();
    }

    #[tokio::test]
    async fn lf_content_length_initialize_roundtrips() {
        let (_cfg, _root, server) = fixture();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server_task =
            tokio::spawn(async move { server.serve_io(server_read, server_write).await });

        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "codex-probe", "version": "0"}
            }
        })
        .to_string();
        let header = format!("Content-Length: {}\n\n", init.len());
        client_write.write_all(header.as_bytes()).await.unwrap();
        client_write.write_all(init.as_bytes()).await.unwrap();
        client_write.flush().await.unwrap();

        let header = read_frame_header(&mut client_read)
            .await
            .unwrap()
            .expect("response header");
        let len = parse_content_length(&header).unwrap();
        let mut body = vec![0u8; len];
        client_read.read_exact(&mut body).await.unwrap();
        let response: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["serverInfo"]["name"], "chan");

        drop(client_write);
        server_task.abort();
    }

    #[tokio::test]
    async fn newline_initialize_still_roundtrips() {
        let (_cfg, _root, server) = fixture();
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server_task =
            tokio::spawn(async move { server.serve_io(server_read, server_write).await });

        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "probe", "version": "0"}
            }
        })
        .to_string();
        client_write.write_all(init.as_bytes()).await.unwrap();
        client_write.write_all(b"\n").await.unwrap();
        client_write.flush().await.unwrap();

        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            client_read.read_exact(&mut byte).await.unwrap();
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        let response: serde_json::Value = serde_json::from_slice(&line).unwrap();

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["serverInfo"]["name"], "chan");

        drop(client_write);
        server_task.abort();
    }

    // A pretty-printed framed body reaches the line-oriented service as one
    // line, so the session is not torn down by a message split in pieces.
    #[tokio::test]
    async fn a_pretty_printed_frame_becomes_one_line() {
        let body = b"{\r\n  \"jsonrpc\": \"2.0\",\n  \"method\": \"ping\"\n}";
        let mut framed = Vec::new();
        write_content_length_frame(&mut framed, body).await.unwrap();
        let mut lines = Vec::new();
        content_length_to_lines(&framed[..], &mut lines)
            .await
            .unwrap();
        assert_eq!(lines.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(lines.last(), Some(&b'\n'));
        let message: serde_json::Value =
            serde_json::from_slice(&lines[..lines.len() - 1]).expect("one JSON message");
        assert_eq!(message["method"], "ping");
    }

    async fn write_content_length_frame<W>(writer: &mut W, body: &[u8]) -> std::io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        writer.write_all(header.as_bytes()).await?;
        writer.write_all(body).await?;
        writer.flush().await
    }

    fn open_idle_workspace() -> (TempDir, TempDir, Arc<Workspace>) {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        workspace.stop_open_recovery();
        (cfg, root, workspace)
    }

    /// Hold `tool` after its request's cancellation checks, cancel the
    /// request, wait until the cancel reaches the body's flag, then let the
    /// body run. Returns the reply and the workspace's strong count at it.
    async fn cancel_a_held_call(
        workspace: &Arc<Workspace>,
        tool: &str,
        arguments: serde_json::Value,
    ) -> (serde_json::Value, usize) {
        let weak = Arc::downgrade(workspace);
        let mut hold = test_hooks::arm_tool_hold(workspace.root().to_path_buf());
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(peer);
        let session = tokio::spawn(weak_server(weak.clone()).serve_io(read, write));
        let (read, mut write) = tokio::io::split(client);
        let mut read = BufReader::new(read);
        initialize(&mut read, &mut write).await;
        write_rpc(
            &mut write,
            serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}}),
        )
        .await;
        let cancel = hold.entered().await;
        write_rpc(
            &mut write,
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 3, "reason": "test cancellation"}}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while !cancel.load(Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the request's cancellation did not reach its tool body");
        hold.release();
        let reply = read_rpc(&mut read).await;
        let strong = weak.strong_count();
        session.abort();
        (reply, strong)
    }

    /// A tool whose tenant's cell is held, as a reset or an import holds it
    /// for its swap, waits for the cell without a thread of the blocking
    /// pool: on a pool of one thread, other blocking work runs while the
    /// tool waits, and the tool answers once the cell is let go.
    #[test]
    fn a_tool_waiting_for_a_held_cell_takes_no_thread_of_the_pool() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (_cfg, _root, workspace) = open_idle_workspace();
        workspace.write_text("a.md", "a").unwrap();
        let cell = Arc::new(tokio::sync::RwLock::new(Some(workspace)));
        let (holding, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = {
            let cell = Arc::clone(&cell);
            std::thread::spawn(move || {
                let _guard = cell.blocking_write();
                holding.send(()).unwrap();
                let _ = released.recv_timeout(Duration::from_secs(20));
            })
        };
        held.recv_timeout(Duration::from_secs(10))
            .expect("fixture: the cell is held");
        let outcome = runtime.block_on(async {
            let resolving = Arc::clone(&cell);
            let resolver: Arc<WorkspaceResolver> = Arc::new(move || {
                let cell = Arc::clone(&resolving);
                Box::pin(async move { cell.read().await.clone() })
            });
            let tool = tokio::spawn(run_tool(
                "list_files",
                serde_json::json!({}),
                resolver,
                request_context(),
            ));
            // The tool waits for the cell by now.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let pool_free =
                tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(|| ()))
                    .await
                    .is_ok();
            let _ = release.send(());
            let answered = tokio::time::timeout(Duration::from_secs(10), tool)
                .await
                .map(|joined| joined.unwrap().is_ok());
            (pool_free, answered)
        });
        holder.join().unwrap();
        runtime.shutdown_background();
        assert_eq!(
            outcome,
            (true, Ok(true)),
            "(another blocking job ran while the tool waited for the cell, the tool answered)"
        );
    }

    #[tokio::test]
    async fn dropping_a_request_sets_its_running_body_cancel_flag() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_cfg, _root, workspace) = open_idle_workspace();
            workspace.write_text("a.md", "a").unwrap();
            let weak = Arc::downgrade(&workspace);
            let resolver = weak.clone();
            let context = request_context();
            let token = context.ct.clone();
            let mut hold = test_hooks::arm_tool_hold(workspace.root().to_path_buf());
            let request = tokio::spawn(run_tool(
                "list_files",
                serde_json::json!({}),
                Arc::new(move || Box::pin(std::future::ready(resolver.upgrade()))),
                context,
            ));
            let cancel = hold.entered().await;
            request.abort();
            assert!(request.await.unwrap_err().is_cancelled());
            let was_cancelled = cancel.load(Ordering::Relaxed);
            hold.release();
            let answer = hold.answered().await;

            assert!(
                !token.is_cancelled(),
                "the token must not mask a dropped future"
            );
            assert!(
                was_cancelled,
                "dropping the request left its body uncancelled"
            );
            assert_eq!(answer, Err("request cancelled".into()));
            assert_eq!(weak.strong_count(), 1, "the body kept its workspace");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mcp_cancel_stops_a_running_list_files() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_cfg, _root, workspace) = open_idle_workspace();
            workspace.write_text("a.md", "a").unwrap();
            let (reply, strong) =
                cancel_a_held_call(&workspace, "list_files", serde_json::json!({})).await;
            assert_eq!(reply["error"]["message"], "request cancelled", "{reply}");
            assert_eq!(strong, 1, "the cancelled body kept its workspace");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mcp_cancel_stops_a_running_workspace_search() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_cfg, _root, workspace) = open_idle_workspace();
            workspace.write_text("a.md", "a").unwrap();
            // No seed: the search's tree walk is the only loop that can stop it.
            let arguments = serde_json::json!({"query": "absent-token"});
            let (reply, strong) =
                cancel_a_held_call(&workspace, "workspace_search", arguments).await;
            assert_eq!(reply["error"]["message"], "request cancelled", "{reply}");
            assert_eq!(strong, 1, "the cancelled body kept its workspace");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mcp_cancel_stops_a_running_cold_repo_report() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_cfg, _root, workspace) = open_idle_workspace();
            workspace.write_text("a.rs", "fn a() {}\n").unwrap();
            let (reply, strong) =
                cancel_a_held_call(&workspace, "repo_report", serde_json::json!({})).await;
            assert_eq!(reply["error"]["message"], "request cancelled", "{reply}");
            assert_eq!(strong, 1, "the cancelled body kept its workspace");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mcp_cancel_stops_a_cold_repo_report_scoped_by_prefix_or_paths() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for arguments in [
                serde_json::json!({"prefix": "src"}),
                serde_json::json!({"paths": ["src/a.rs"]}),
            ] {
                let (_cfg, _root, workspace) = open_idle_workspace();
                workspace.create_dir("src").unwrap();
                workspace.write_text("src/a.rs", "fn a() {}\n").unwrap();
                let (reply, strong) =
                    cancel_a_held_call(&workspace, "repo_report", arguments.clone()).await;
                assert_eq!(
                    reply["error"]["message"], "request cancelled",
                    "{arguments}: {reply}"
                );
                assert_eq!(
                    strong, 1,
                    "{arguments}: the cancelled body kept its workspace"
                );
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mcp_cancel_reports_a_successful_write_result() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_cfg, _root, workspace) = open_idle_workspace();
            let arguments = serde_json::json!({"path": "done.md", "content": "landed"});
            let (reply, strong) = cancel_a_held_call(&workspace, "write_file", arguments).await;
            assert!(
                reply.get("error").is_none(),
                "a finished write answered {reply}"
            );
            assert!(reply["result"]["content"][0]["text"].is_string(), "{reply}");
            assert_eq!(workspace.read_text("done.md").unwrap(), "landed");
            assert_eq!(strong, 1, "the finished body kept its workspace");
        })
        .await
        .unwrap();
    }

    /// A standalone server cannot verify a hosted base, so a supplied one is
    /// refused before the file is touched, over the wire and through
    /// `tools::execute` alike, while an explicit null reads as absent.
    #[tokio::test]
    async fn standalone_server_refuses_expected_base() {
        const REFUSAL: &str = "expected_base needs a hosted chan server; omit it";
        tokio::time::timeout(Duration::from_secs(10), async {
            let (_cfg, root, server) = fixture();
            let kept = root.path().join("kept.md");
            std::fs::write(&kept, "original").unwrap();
            let modified = std::fs::metadata(&kept).unwrap().modified().unwrap();
            let base = serde_json::json!({
                "path": "kept.md",
                "epoch": "0123456789abcdef0123456789abcdef",
                "version": 3,
                "checkpoint": {
                    "version": 3,
                    "mtime_ns": "1700000000000000000",
                    "size": 8,
                    "sha256": "0123456789abcdef".repeat(4),
                },
            });
            let workspace = (server.workspace_for)().await.unwrap();
            let (client, peer) = tokio::io::duplex(64 * 1024);
            let (read, write) = tokio::io::split(peer);
            let session = tokio::spawn(server.clone().serve_io(read, write));
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            initialize(&mut read, &mut write).await;

            let based = [
                (
                    "read_file",
                    serde_json::json!({"path": "kept.md", "expected_base": base}),
                ),
                (
                    "write_file",
                    serde_json::json!({"path": "kept.md", "content": "must not land",
                        "expected_base": base}),
                ),
            ];
            for (id, (name, arguments)) in (3..).zip(based.iter()) {
                write_rpc(
                    &mut write,
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}}),
                )
                .await;
                let reply = read_rpc(&mut read).await;
                assert_eq!(
                    reply["error"],
                    serde_json::json!({"code": -32603, "message": format!("tool error: {REFUSAL}")}),
                    "{name} with a base answered {reply}"
                );
                assert!(reply.get("result").is_none(), "{reply}");
            }
            let ctx = ToolContext::new(workspace);
            for (name, arguments) in &based {
                match tools::execute(name, arguments, &ctx) {
                    Err(LlmError::Tool(message)) => assert_eq!(message, REFUSAL, "{name}"),
                    other => panic!("{name} with a base answered {other:?}"),
                }
            }
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), "original");
            assert_eq!(
                std::fs::metadata(&kept).unwrap().modified().unwrap(),
                modified,
                "a refused write touched the file"
            );

            write_rpc(
                &mut write,
                serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                    "params": {"name": "read_file",
                        "arguments": {"path": "kept.md", "expected_base": null}}}),
            )
            .await;
            let reply = read_rpc(&mut read).await;
            let text = reply["result"]["content"][0]["text"].as_str();
            let page: serde_json::Value =
                serde_json::from_str(text.unwrap_or_else(|| panic!("{reply}"))).unwrap();
            assert_eq!(page["content"], "original", "{reply}");
            write_rpc(
                &mut write,
                serde_json::json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call",
                    "params": {"name": "write_file", "arguments": {"path": "kept.md",
                        "content": "landed over the wire", "expected_base": null}}}),
            )
            .await;
            let reply = read_rpc(&mut read).await;
            assert!(reply.get("error").is_none(), "{reply}");
            assert_eq!(
                std::fs::read_to_string(&kept).unwrap(),
                "landed over the wire"
            );

            let page = tools::execute(
                "read_file",
                &serde_json::json!({"path": "kept.md", "expected_base": null}),
                &ctx,
            )
            .unwrap();
            assert_eq!(page["content"], "landed over the wire");
            let written = tools::execute(
                "write_file",
                &serde_json::json!({"path": "kept.md", "content": "landed directly",
                    "expected_base": null}),
                &ctx,
            )
            .unwrap();
            assert_eq!(written["bytes_written"], "landed directly".len());
            assert_eq!(std::fs::read_to_string(&kept).unwrap(), "landed directly");
            session.abort();
        })
        .await
        .unwrap();
    }

    // A hosted server answers `read_file` and `write_file` through its text
    // adapter. These tests script the adapter and read both what the server
    // answers and what it handed the adapter.

    /// A history id with a leading zero and letters, which a numeric or
    /// case-folding reading would change.
    const E1: &str = "0123456789abcdef0123456789abcdef";
    /// Differs from `E1` only in its high half, which a compare of the low
    /// half alone would miss.
    const E2: &str = "fedcba98765432100123456789abcdef";
    /// The head version of the fixture bases.
    const H: u64 = 7;
    /// The time the clean fixture checkpoint proves.
    const T: i64 = 1_700_000_000_123_456_789;
    /// A host path an adapter's error text or base can carry.
    const MARKER: &str = "/home/hostuser/chan-marker/notes.md";
    /// The part of `MARKER` no answer may show.
    const MARKER_TOKEN: &str = "chan-marker";
    const STALE_TEXT: &str = "stale base: the file changed; re-read from offset 0 before retrying";
    const BUSY_TEXT: &str = "path busy: retry shortly";
    const UNFLUSHED_TEXT: &str =
        "write unflushed: applied, disk publication unconfirmed; do not replay";
    const UNRECORDED_TEXT: &str = "write unrecorded: outcome unknown; re-read before any retry";

    fn sha256_hex() -> String {
        "0123456789abcdef".repeat(4)
    }

    /// A checkpoint that proves the head version `H` on disk at `T`.
    fn clean_checkpoint() -> HostedCheckpoint {
        HostedCheckpoint {
            version: Some(H),
            mtime_ns: Some(T.to_string()),
            size: 42,
            sha256: sha256_hex(),
        }
    }

    fn hosted_base(path: &str, epoch: &str, checkpoint: Option<HostedCheckpoint>) -> HostedBase {
        HostedBase {
            path: path.to_owned(),
            epoch: epoch.to_owned(),
            version: H,
            checkpoint,
        }
    }

    fn clean_base(path: &str) -> HostedBase {
        hosted_base(path, E1, Some(clean_checkpoint()))
    }

    /// A base whose path is a host path, which no document lineage mints.
    fn unsafe_base() -> HostedBase {
        clean_base(MARKER)
    }

    /// The wire form of `base`, written field by field so an expectation does
    /// not lean on the serializer it checks.
    fn base_json(base: &HostedBase) -> Value {
        json!({
            "path": base.path,
            "epoch": base.epoch,
            "version": base.version,
            "checkpoint": base.checkpoint.as_ref().map(|checkpoint| json!({
                "version": checkpoint.version,
                "mtime_ns": checkpoint.mtime_ns,
                "size": checkpoint.size,
                "sha256": checkpoint.sha256,
            })),
        })
    }

    fn page(
        content: &str,
        size: u64,
        mtime_ns: Option<i64>,
        base: Option<HostedBase>,
    ) -> HostedPage {
        HostedPage {
            content: content.to_owned(),
            size,
            mtime_ns,
            base,
        }
    }

    fn written(mtime_ns: Option<i64>, applied_base: Option<HostedBase>) -> HostedWritten {
        HostedWritten {
            mtime_ns,
            applied_base,
        }
    }

    /// A tool failure as the wire carries it: always -32603, with `data` only
    /// for a typed outcome.
    fn tool_error(message: &str, data: Option<Value>) -> Value {
        let mut error = json!({"code": -32603, "message": message});
        if let Some(data) = data {
            error["data"] = data;
        }
        error
    }

    fn stale_error(current_base: Option<&HostedBase>) -> Value {
        tool_error(
            STALE_TEXT,
            Some(json!({"code": "stale_base", "current_base": current_base.map(base_json)})),
        )
    }

    fn unflushed_error(applied_base: Option<&HostedBase>) -> Value {
        tool_error(
            UNFLUSHED_TEXT,
            Some(json!({"code": "write_unflushed", "applied_base": applied_base.map(base_json)})),
        )
    }

    /// One adapter call, as the server made it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum StubCall {
        Read {
            path: String,
            offset: u64,
            expected_base: Option<HostedBase>,
        },
        Write {
            path: String,
            content: String,
            expected_base: Option<HostedBase>,
            expected_mtime_ns: Option<i64>,
        },
    }

    impl StubCall {
        fn path(&self) -> &str {
            match self {
                StubCall::Read { path, .. } | StubCall::Write { path, .. } => path,
            }
        }

        fn offset(&self) -> u64 {
            match self {
                StubCall::Read { offset, .. } => *offset,
                StubCall::Write { .. } => 0,
            }
        }

        fn content(&self) -> &str {
            match self {
                StubCall::Write { content, .. } => content,
                StubCall::Read { .. } => "",
            }
        }
    }

    /// Where a stub write waits for its release.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Park {
        /// On entry, before anything else.
        Entry,
        /// At the issue point, before it reads the cancel flag.
        Issue,
        /// After it issued its mutation, before it reports.
        Issued,
    }

    // A script's error is boxed: clippy's large-error lint covers closures,
    // and the stub unboxes it into the adapter's own error.
    type Scripted<T> = Result<T, Box<HostedTextError>>;
    type ReadScript = Box<dyn Fn(&StubCall) -> Scripted<HostedPage> + Send + Sync>;
    type WriteScript = Box<dyn Fn(&StubCall) -> Scripted<HostedWritten> + Send + Sync>;

    /// A scripted adapter. It records each call with its cancel flag when the
    /// server builds the call's future, answers from its scripts, can park a
    /// read on entry or a write at one `Park` point until released, issues a
    /// write only while the flag is clear at its issue point, and records the
    /// flag each of its futures sees as it drops.
    struct StubHosted {
        read: ReadScript,
        write: WriteScript,
        park_reads: bool,
        park_writes: Option<Park>,
        parked: AtomicUsize,
        release: tokio::sync::Semaphore,
        issued: AtomicUsize,
        calls: std::sync::Mutex<Vec<(StubCall, Arc<AtomicBool>)>>,
        issue_flags: std::sync::Mutex<Vec<bool>>,
        dropped: std::sync::Mutex<Vec<bool>>,
    }

    /// Records the cancel flag as the adapter future that owns it drops.
    struct DropProbe<'a> {
        cancel: Arc<AtomicBool>,
        dropped: &'a std::sync::Mutex<Vec<bool>>,
    }

    impl Drop for DropProbe<'_> {
        fn drop(&mut self) {
            if let Ok(mut dropped) = self.dropped.lock() {
                dropped.push(self.cancel.load(Ordering::SeqCst));
            }
        }
    }

    fn unscripted() -> Box<HostedTextError> {
        Box::new(HostedTextError::Other(LlmError::Tool(
            "unscripted stub call".into(),
        )))
    }

    impl StubHosted {
        fn new<R, W>(read: R, write: W) -> Self
        where
            R: Fn(&StubCall) -> Scripted<HostedPage> + Send + Sync + 'static,
            W: Fn(&StubCall) -> Scripted<HostedWritten> + Send + Sync + 'static,
        {
            Self {
                read: Box::new(read),
                write: Box::new(write),
                park_reads: false,
                park_writes: None,
                parked: AtomicUsize::new(0),
                release: tokio::sync::Semaphore::new(0),
                issued: AtomicUsize::new(0),
                calls: std::sync::Mutex::new(Vec::new()),
                issue_flags: std::sync::Mutex::new(Vec::new()),
                dropped: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn reads<R>(read: R) -> Self
        where
            R: Fn(&StubCall) -> Scripted<HostedPage> + Send + Sync + 'static,
        {
            Self::new(read, |_| Err(unscripted()))
        }

        fn writes<W>(write: W) -> Self
        where
            W: Fn(&StubCall) -> Scripted<HostedWritten> + Send + Sync + 'static,
        {
            Self::new(|_| Err(unscripted()), write)
        }

        fn park_reads(mut self) -> Self {
            self.park_reads = true;
            self
        }

        fn park_writes(mut self, at: Park) -> Self {
            self.park_writes = Some(at);
            self
        }

        fn calls(&self) -> Vec<StubCall> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(call, _)| call.clone())
                .collect()
        }

        /// The cancel flag the server handed the `index`th call.
        fn flag(&self, index: usize) -> Arc<AtomicBool> {
            Arc::clone(&self.calls.lock().unwrap()[index].1)
        }

        fn parked(&self) -> usize {
            self.parked.load(Ordering::SeqCst)
        }

        fn issued(&self) -> usize {
            self.issued.load(Ordering::SeqCst)
        }

        fn issue_flags(&self) -> Vec<bool> {
            self.issue_flags.lock().unwrap().clone()
        }

        fn dropped(&self) -> Vec<bool> {
            self.dropped.lock().unwrap().clone()
        }

        /// Wait up to 5 s until `count` calls in all have parked.
        async fn wait_parked(&self, count: usize) -> bool {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.parked() < count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok()
        }

        /// Let one parked call go on.
        fn release_one(&self) {
            self.release.add_permits(1);
        }

        /// Let every parked call, and every later one, go on.
        fn release_all(&self) {
            self.release.close();
        }

        fn record(&self, call: StubCall, cancel: &Arc<AtomicBool>) -> DropProbe<'_> {
            self.calls.lock().unwrap().push((call, Arc::clone(cancel)));
            DropProbe {
                cancel: Arc::clone(cancel),
                dropped: &self.dropped,
            }
        }

        async fn park(&self) {
            self.parked.fetch_add(1, Ordering::SeqCst);
            // A closed semaphore lets every call through, so a failing test
            // never leaves one parked.
            if let Ok(permit) = self.release.acquire().await {
                permit.forget();
            }
        }

        async fn park_write_at(&self, at: Park) {
            if self.park_writes == Some(at) {
                self.park().await;
            }
        }
    }

    impl HostedText for StubHosted {
        fn read(
            &self,
            path: String,
            offset: u64,
            expected_base: Option<HostedBase>,
            cancel: Arc<AtomicBool>,
        ) -> HostedFuture<'_, HostedPage> {
            let call = StubCall::Read {
                path,
                offset,
                expected_base,
            };
            let probe = self.record(call.clone(), &cancel);
            Box::pin(async move {
                let _probe = probe;
                if self.park_reads {
                    self.park().await;
                }
                (self.read)(&call).map_err(|error| *error)
            })
        }

        fn write(
            &self,
            path: String,
            content: String,
            expected_base: Option<HostedBase>,
            expected_mtime_ns: Option<i64>,
            cancel: Arc<AtomicBool>,
        ) -> HostedFuture<'_, HostedWritten> {
            let call = StubCall::Write {
                path,
                content,
                expected_base,
                expected_mtime_ns,
            };
            let probe = self.record(call.clone(), &cancel);
            Box::pin(async move {
                let _probe = probe;
                self.park_write_at(Park::Entry).await;
                self.park_write_at(Park::Issue).await;
                // The issue point: the mutation goes out only while the flag
                // is clear, and once out it is reported whatever the flag.
                let cancelled = cancel.load(Ordering::SeqCst);
                self.issue_flags.lock().unwrap().push(cancelled);
                if cancelled {
                    return Err(HostedTextError::Cancelled);
                }
                self.issued.fetch_add(1, Ordering::SeqCst);
                self.park_write_at(Park::Issued).await;
                (self.write)(&call).map_err(|error| *error)
            })
        }
    }

    /// A hosted server over `stub` whose resolver never yields a workspace,
    /// so a text tool that reached the resolver would answer `workspace is
    /// closed`.
    fn hosted_server(stub: &Arc<StubHosted>) -> Server {
        Server::hosted(|| std::future::ready(None), Arc::<StubHosted>::clone(stub))
    }

    /// A tool's answer as JSON: the object a success carries as its text, or
    /// the error object a failure carries.
    fn decoded(answer: std::result::Result<String, ErrorData>) -> Result<Value, Value> {
        answer
            .map(|text| serde_json::from_str(&text).unwrap())
            .map_err(|error| serde_json::to_value(error).unwrap())
    }

    async fn read_hosted(server: &Server, path: &str, offset: Option<u64>) -> Result<Value, Value> {
        let params = ReadFileParams {
            path: path.to_owned(),
            offset,
            expected_base: None,
        };
        decoded(
            server
                .read_file(Parameters(params), request_context())
                .await,
        )
    }

    async fn write_hosted(server: &Server, path: &str, content: &str) -> Result<Value, Value> {
        let params = WriteFileParams {
            path: path.to_owned(),
            content: content.to_owned(),
            expected_mtime_ns: None,
            expected_base: None,
        };
        decoded(
            server
                .write_file(Parameters(params), request_context())
                .await,
        )
    }

    /// Wait up to 1 s for `flag` to be set.
    async fn wait_set(flag: &AtomicBool) -> bool {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !flag.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    }

    /// How a client frames its messages.
    #[derive(Debug, Clone, Copy)]
    enum Framing {
        Newline,
        ContentLength,
    }

    /// An initialized client session with a server over an in-memory pipe.
    struct Wire {
        framing: Framing,
        read: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        session: tokio::task::JoinHandle<crate::error::Result<()>>,
        next_id: u64,
    }

    impl Drop for Wire {
        fn drop(&mut self) {
            self.session.abort();
        }
    }

    impl Wire {
        async fn open(server: Server, framing: Framing) -> Self {
            let (client, peer) = tokio::io::duplex(64 * 1024);
            let (read, write) = tokio::io::split(peer);
            let session = tokio::spawn(server.serve_io(read, write));
            let (read, write) = tokio::io::split(client);
            let mut wire = Wire {
                framing,
                read: BufReader::new(read),
                write,
                session,
                next_id: 3,
            };
            match framing {
                Framing::Newline => initialize(&mut wire.read, &mut wire.write).await,
                Framing::ContentLength => {
                    wire.send(json!({
                        "jsonrpc": "2.0", "id": 1, "method": "initialize",
                        "params": {"protocolVersion": "2024-11-05", "capabilities": {},
                            "clientInfo": {"name": "hosted-test", "version": "0"}}
                    }))
                    .await;
                    assert_eq!(wire.recv().await["result"]["serverInfo"]["name"], "chan");
                    wire.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                        .await;
                    wire.send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}))
                        .await;
                    assert_eq!(wire.recv().await["id"], 2);
                }
            }
            wire
        }

        async fn send(&mut self, message: Value) {
            match self.framing {
                Framing::Newline => write_rpc(&mut self.write, message).await,
                Framing::ContentLength => {
                    write_content_length_frame(&mut self.write, message.to_string().as_bytes())
                        .await
                        .unwrap()
                }
            }
        }

        async fn recv(&mut self) -> Value {
            match self.framing {
                Framing::Newline => read_rpc(&mut self.read).await,
                Framing::ContentLength => {
                    let header = read_frame_header(&mut self.read)
                        .await
                        .unwrap()
                        .expect("a reply frame");
                    let mut body = vec![0u8; parse_content_length(&header).unwrap()];
                    self.read.read_exact(&mut body).await.unwrap();
                    serde_json::from_slice(&body).unwrap()
                }
            }
        }

        /// Send a tool call and return its request id.
        async fn start(&mut self, name: &str, arguments: Value) -> u64 {
            let id = self.next_id;
            self.next_id += 1;
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}))
                .await;
            id
        }

        /// Call a tool and return its reply.
        async fn call(&mut self, name: &str, arguments: Value) -> Value {
            let id = self.start(name, arguments).await;
            let reply = self.recv().await;
            assert_eq!(reply["id"], id, "{reply}");
            reply
        }

        async fn cancel(&mut self, id: u64) {
            self.send(
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": id, "reason": "test cancellation"}}),
            )
            .await;
        }
    }

    /// The answer a reply carries: its text decoded on success, its error
    /// object on failure.
    fn reply_answer(reply: &Value) -> Result<Value, Value> {
        match reply.get("error") {
            Some(error) => {
                assert!(reply.get("result").is_none(), "{reply}");
                Err(error.clone())
            }
            None => {
                let text = reply["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{reply}"));
                Ok(serde_json::from_str(text).unwrap())
            }
        }
    }

    /// An adapter error a hosted call can end with, scripted by the request
    /// path, and the error object it must answer.
    struct ErrorRow {
        path: &'static str,
        on_read: bool,
        error: HostedTextError,
        answer: Value,
    }

    fn error_rows() -> Vec<ErrorRow> {
        let row = |path, on_read, error, answer| ErrorRow {
            path,
            on_read,
            error,
            answer,
        };
        let stale = clean_base("rows/stale.md");
        let unflushed = clean_base("rows/unflushed.md");
        vec![
            row(
                "rows/stale.md",
                true,
                HostedTextError::Stale {
                    current_base: Some(stale.clone()),
                },
                stale_error(Some(&stale)),
            ),
            row(
                "rows/stale-null.md",
                true,
                HostedTextError::Stale { current_base: None },
                stale_error(None),
            ),
            row(
                "rows/stale-unsafe.md",
                true,
                HostedTextError::Stale {
                    current_base: Some(unsafe_base()),
                },
                stale_error(None),
            ),
            row(
                "rows/busy.md",
                true,
                HostedTextError::Busy,
                tool_error(BUSY_TEXT, Some(json!({"code": "path_busy"}))),
            ),
            row(
                "rows/unflushed.md",
                false,
                HostedTextError::Unflushed {
                    applied_base: Some(unflushed.clone()),
                },
                unflushed_error(Some(&unflushed)),
            ),
            row(
                "rows/unflushed-null.md",
                false,
                HostedTextError::Unflushed { applied_base: None },
                unflushed_error(None),
            ),
            row(
                "rows/unflushed-unsafe.md",
                false,
                HostedTextError::Unflushed {
                    applied_base: Some(unsafe_base()),
                },
                unflushed_error(None),
            ),
            row(
                "rows/unrecorded.md",
                false,
                HostedTextError::Unrecorded,
                tool_error(UNRECORDED_TEXT, Some(json!({"code": "write_unrecorded"}))),
            ),
            row(
                "rows/cancelled.md",
                true,
                HostedTextError::Cancelled,
                tool_error("request cancelled", None),
            ),
            row(
                "rows/closed.md",
                true,
                HostedTextError::Closed,
                tool_error("workspace is closed", None),
            ),
            row(
                "rows/core.md",
                true,
                HostedTextError::Other(LlmError::Core(format!("cannot open {MARKER}"))),
                tool_error("workspace operation failed", None),
            ),
            row(
                "rows/path-refused.md",
                true,
                HostedTextError::Other(LlmError::PathRefused(format!("refusing {MARKER}"))),
                tool_error(
                    "path refused: not editable, not a regular file, or escapes workspace root",
                    None,
                ),
            ),
            row(
                "rows/io.md",
                true,
                HostedTextError::Other(LlmError::Io(format!("{MARKER}: denied"))),
                tool_error("i/o error", None),
            ),
            row(
                "rows/mcp.md",
                true,
                HostedTextError::Other(LlmError::Mcp(format!("socket {MARKER}"))),
                tool_error("mcp error", None),
            ),
            row(
                "rows/write-conflict.md",
                false,
                HostedTextError::Other(LlmError::WriteConflict {
                    current_mtime_ns: Some(T),
                }),
                tool_error(
                    &format!("write conflict: file changed on disk (current mtime ns: Some({T}))"),
                    None,
                ),
            ),
        ]
    }

    /// The scripted error for a request path.
    fn row_error(path: &str) -> Box<HostedTextError> {
        error_rows()
            .into_iter()
            .find(|row| row.path == path)
            .map_or_else(unscripted, |row| Box::new(row.error))
    }

    /// A hosted page answers every field a disk page answers, its path in the
    /// request's spelling, plus the base it was cut from; a hosted write
    /// answers its applied base. A base's nullable members are written out as
    /// null, never left out.
    #[tokio::test]
    async fn hosted_answers_carry_bases_and_every_existing_field() {
        fn open_base() -> HostedBase {
            let checkpoint = HostedCheckpoint {
                version: None,
                mtime_ns: None,
                ..clean_checkpoint()
            };
            hosted_base("notes/draft.md", E1, Some(checkpoint))
        }
        fn bare_base() -> HostedBase {
            hosted_base("notes/draft.md", E1, None)
        }
        let stub = Arc::new(StubHosted::new(
            |call| {
                Ok(match call.offset() {
                    6 => page("second", 40, Some(T), Some(clean_base("notes/draft.md"))),
                    12 => page("rest", 16, None, Some(open_base())),
                    _ => page("bare", 4, None, Some(bare_base())),
                })
            },
            |call| {
                Ok(match call.content() {
                    "new text" => written(Some(T), Some(clean_base("notes/draft.md"))),
                    "open" => written(None, Some(open_base())),
                    _ => written(None, Some(bare_base())),
                })
            },
        ));
        let server = hosted_server(&stub);
        let spelled = "notes//draft.md";
        let clean = base_json(&clean_base("notes/draft.md"));
        let open = base_json(&open_base());
        let bare = base_json(&bare_base());
        assert_eq!(open["checkpoint"]["version"], Value::Null);
        assert_eq!(bare["checkpoint"], Value::Null);

        assert_eq!(
            read_hosted(&server, spelled, Some(6)).await,
            Ok(json!({
                "path": spelled,
                "content": "second",
                "size": 40,
                "mtime_ns": T,
                "truncated": true,
                "next_offset": 12,
                "note": "file page at byte 6 truncated; full size 40",
                "base": clean,
            }))
        );
        assert_eq!(
            read_hosted(&server, spelled, Some(12)).await,
            Ok(json!({"path": spelled, "content": "rest", "size": 16, "base": open}))
        );
        assert_eq!(
            read_hosted(&server, spelled, None).await,
            Ok(json!({"path": spelled, "content": "bare", "size": 4, "base": bare}))
        );
        assert_eq!(
            write_hosted(&server, spelled, "new text").await,
            Ok(json!({
                "path": spelled,
                "bytes_written": 8,
                "mtime_ns": T,
                "applied_base": clean,
            }))
        );
        assert_eq!(
            write_hosted(&server, spelled, "open").await,
            Ok(json!({"path": spelled, "bytes_written": 4, "applied_base": open}))
        );
        assert_eq!(
            write_hosted(&server, spelled, "bare").await,
            Ok(json!({"path": spelled, "bytes_written": 4, "applied_base": bare}))
        );
    }

    /// A hosted document cut with `text_page` pages exactly as the same text
    /// read from disk does, so a model walks either the same way. In the
    /// first text every page ends inside a character; in the all-ASCII one
    /// each page after the first ends `READ_FILE_CAP_BYTES` past the three
    /// bytes before its offset that the disk read looks back over.
    #[tokio::test]
    async fn hosted_pages_split_like_disk_pages() {
        let cap = tools::READ_FILE_CAP_BYTES;
        let split = format!(
            "{}\u{e9}{}\u{20ac}{}\u{10348}tail",
            "x".repeat(cap - 1),
            "y".repeat(cap - 6),
            "z".repeat(cap - 7),
        );
        let ascii = "a".repeat(2 * cap);
        for (name, text, expected_pages) in [("paged.md", split, 4), ("ascii.md", ascii, 3)] {
            let (_cfg, root, standalone) = fixture();
            std::fs::write(root.path().join(name), &text).unwrap();
            let ctx = ToolContext::new((standalone.workspace_for)().await.unwrap());
            let served = text.clone();
            let stub = Arc::new(StubHosted::reads(move |call| {
                let content = tools::text_page(&served, call.offset())
                    .map_err(|error| Box::new(HostedTextError::Other(error)))?;
                Ok(page(content, served.len() as u64, None, None))
            }));
            let server = hosted_server(&stub);
            let mut offset = 0_u64;
            let mut pages = 0;
            loop {
                let disk =
                    tools::execute("read_file", &json!({"path": name, "offset": offset}), &ctx)
                        .unwrap();
                let hosted = read_hosted(&server, name, Some(offset)).await.unwrap();
                for key in ["content", "size", "truncated", "next_offset", "note"] {
                    assert!(
                        hosted.get(key) == disk.get(key),
                        "{name} page {pages} at byte {offset}: `{key}` differs from the disk page"
                    );
                }
                pages += 1;
                match disk.get("next_offset") {
                    Some(next) => offset = next.as_u64().unwrap(),
                    None => break,
                }
                assert!(pages < 8, "{name}: the disk read did not reach the end");
            }
            assert_eq!(pages, expected_pages, "{name}");
        }
    }

    /// A page past the cap is an adapter fault and never reaches a client;
    /// a page of exactly the cap is answered.
    #[tokio::test]
    async fn hosted_read_refuses_a_page_over_the_cap() {
        let cap = tools::READ_FILE_CAP_BYTES;
        let stub = Arc::new(StubHosted::reads(move |call| {
            let length = if call.path() == "over.md" {
                cap + 1
            } else {
                cap
            };
            Ok(page(&"x".repeat(length), length as u64, None, None))
        }));
        let server = hosted_server(&stub);
        assert_eq!(
            read_hosted(&server, "over.md", None).await,
            Err(tool_error("workspace operation failed", None))
        );
        let at_cap = read_hosted(&server, "at.md", None).await;
        assert!(
            at_cap == Ok(json!({"path": "at.md", "content": "x".repeat(cap), "size": cap})),
            "a page of exactly the cap was not answered whole"
        );
    }

    /// chan-llm cannot prove a time, only refute one: a negative time, or a
    /// time beside a base whose checkpoint does not hold that base's version
    /// at that time, is left out of the answer.
    #[tokio::test]
    async fn hosted_answers_omit_mtime_ns_their_base_does_not_prove() {
        /// The adapter's time and base for a request path, and the time the
        /// answer may carry.
        struct Case {
            name: &'static str,
            mtime_ns: Option<i64>,
            base: Option<HostedBase>,
            kept: Option<i64>,
        }
        fn cases() -> Vec<Case> {
            let case = |name: &'static str,
                        mtime_ns,
                        checkpoint: Option<Option<HostedCheckpoint>>,
                        kept| Case {
                name,
                mtime_ns,
                base: checkpoint.map(|checkpoint| hosted_base(name, E1, checkpoint)),
                kept,
            };
            let clean = || Some(Some(clean_checkpoint()));
            vec![
                case("clean", Some(T), clean(), Some(T)),
                case(
                    "dirty",
                    Some(T),
                    Some(Some(HostedCheckpoint {
                        version: Some(H - 2),
                        ..clean_checkpoint()
                    })),
                    None,
                ),
                case("no-checkpoint", Some(T), Some(None), None),
                case(
                    "null-version",
                    Some(T),
                    Some(Some(HostedCheckpoint {
                        version: None,
                        ..clean_checkpoint()
                    })),
                    None,
                ),
                case(
                    "null-time",
                    Some(T),
                    Some(Some(HostedCheckpoint {
                        mtime_ns: None,
                        ..clean_checkpoint()
                    })),
                    None,
                ),
                case("mismatched", Some(T + 1), clean(), None),
                case("negative-with-base", Some(-1), clean(), None),
                case("negative", Some(-1), None, None),
                case("adapter-none", None, clean(), None),
                case("baseless", Some(T), None, Some(T)),
                case("baseless-zero", Some(0), None, Some(0)),
            ]
        }
        fn case(path: &str) -> Case {
            cases().into_iter().find(|case| case.name == path).unwrap()
        }
        let stub = Arc::new(StubHosted::new(
            |call| {
                let case = case(call.path());
                Ok(page("page", 4, case.mtime_ns, case.base))
            },
            |call| {
                let case = case(call.path());
                Ok(written(case.mtime_ns, case.base))
            },
        ));
        let server = hosted_server(&stub);
        for Case {
            name, base, kept, ..
        } in cases()
        {
            let mut read = json!({"path": name, "content": "page", "size": 4});
            let mut write = json!({"path": name, "bytes_written": 4});
            if let Some(kept) = kept {
                read["mtime_ns"] = json!(kept);
                write["mtime_ns"] = json!(kept);
            }
            if let Some(base) = &base {
                read["base"] = base_json(base);
                write["applied_base"] = base_json(base);
            }
            assert_eq!(
                read_hosted(&server, name, None).await,
                Ok(read),
                "read {name}"
            );
            assert_eq!(
                write_hosted(&server, name, "page").await,
                Ok(write),
                "write {name}"
            );
        }
    }

    /// A hosted text call hands the adapter exactly what the client sent,
    /// decoded, and never resolves the workspace, which still serves the
    /// other tools.
    #[tokio::test]
    async fn hosted_calls_pass_expected_base_and_mtime_to_the_adapter() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let base = clean_base("notes/a.md");
            let stub = Arc::new(StubHosted::new(
                |call| Ok(page("tail", 11, None, Some(clean_base(call.path())))),
                |call| Ok(written(None, Some(clean_base(call.path())))),
            ));
            let resolutions = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&resolutions);
            let server = Server::hosted(
                move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(None)
                },
                Arc::<StubHosted>::clone(&stub),
            );
            let mut wire = Wire::open(server, Framing::Newline).await;
            let read = wire
                .call(
                    "read_file",
                    json!({"path": "notes/a.md", "offset": 7, "expected_base": base_json(&base)}),
                )
                .await;
            let write = wire
                .call(
                    "write_file",
                    json!({"path": "notes/a.md", "content": "replacement",
                        "expected_base": base_json(&base), "expected_mtime_ns": T}),
                )
                .await;
            assert_eq!(
                reply_answer(&read),
                Ok(json!({"path": "notes/a.md", "content": "tail", "size": 11,
                    "base": base_json(&base)}))
            );
            assert_eq!(
                reply_answer(&write),
                Ok(json!({"path": "notes/a.md", "bytes_written": 11,
                    "applied_base": base_json(&base)}))
            );
            assert_eq!(
                stub.calls(),
                vec![
                    StubCall::Read {
                        path: "notes/a.md".into(),
                        offset: 7,
                        expected_base: Some(base.clone()),
                    },
                    StubCall::Write {
                        path: "notes/a.md".into(),
                        content: "replacement".into(),
                        expected_base: Some(base.clone()),
                        expected_mtime_ns: Some(T),
                    },
                ]
            );
            assert_eq!(
                resolutions.load(Ordering::SeqCst),
                0,
                "a hosted text call resolved the workspace"
            );
            // The resolver still serves the other tools, so the count above
            // would have moved had a text call reached it.
            let listed = wire.call("list_files", json!({})).await;
            assert_eq!(
                reply_answer(&listed),
                Err(tool_error("workspace is closed", None))
            );
            assert_eq!(resolutions.load(Ordering::SeqCst), 1);
        })
        .await
        .unwrap();
    }

    /// A read with a base answers only a page of that whole base: another
    /// path, history, version or checkpoint is stale, and so is a page with
    /// no base. A member the client left out reads as null and matches only
    /// a page whose member is null.
    #[tokio::test]
    async fn hosted_read_compares_the_whole_base() {
        tokio::time::timeout(Duration::from_secs(10), async {
            /// The base of the page served at each offset.
            fn served(offset: u64) -> Option<HostedBase> {
                let with = |checkpoint: HostedCheckpoint| {
                    Some(hosted_base("notes/a.md", E1, Some(checkpoint)))
                };
                match offset {
                    0 => Some(clean_base("notes/a.md")),
                    1 => Some(clean_base("notes/b.md")),
                    2 => Some(hosted_base("notes/a.md", E2, Some(clean_checkpoint()))),
                    3 => Some(HostedBase {
                        version: H + 1,
                        ..clean_base("notes/a.md")
                    }),
                    4 => with(HostedCheckpoint {
                        version: Some(H - 2),
                        ..clean_checkpoint()
                    }),
                    5 => with(HostedCheckpoint {
                        sha256: "f".repeat(64),
                        ..clean_checkpoint()
                    }),
                    6 => None,
                    7 => Some(hosted_base("notes/a.md", E1, None)),
                    8 => with(HostedCheckpoint {
                        version: None,
                        mtime_ns: None,
                        ..clean_checkpoint()
                    }),
                    9 => with(HostedCheckpoint {
                        mtime_ns: None,
                        ..clean_checkpoint()
                    }),
                    _ => with(HostedCheckpoint {
                        version: None,
                        ..clean_checkpoint()
                    }),
                }
            }
            let stub = Arc::new(StubHosted::reads(|call| {
                Ok(page("page", call.offset() + 4, None, served(call.offset())))
            }));
            let mut wire = Wire::open(hosted_server(&stub), Framing::Newline).await;
            let whole = base_json(&clean_base("notes/a.md"));
            let mut no_checkpoint = whole.clone();
            no_checkpoint.as_object_mut().unwrap().remove("checkpoint");
            let mut sparse = whole.clone();
            let members = sparse["checkpoint"].as_object_mut().unwrap();
            members.remove("version");
            members.remove("mtime_ns");
            let cases = [
                (&whole, 0, true),
                (&whole, 1, false),
                (&whole, 2, false),
                (&whole, 3, false),
                (&whole, 4, false),
                (&whole, 5, false),
                (&whole, 6, false),
                (&no_checkpoint, 7, true),
                (&no_checkpoint, 0, false),
                (&sparse, 8, true),
                (&sparse, 9, false),
                (&sparse, 10, false),
                (&sparse, 0, false),
            ];
            for (expected_base, offset, matches) in cases {
                let reply = wire
                    .call(
                        "read_file",
                        json!({"path": "notes/a.md", "offset": offset,
                            "expected_base": expected_base}),
                    )
                    .await;
                let current = served(offset);
                let want = if matches {
                    Ok(
                        json!({"path": "notes/a.md", "content": "page", "size": offset + 4,
                        "base": base_json(current.as_ref().unwrap())}),
                    )
                } else {
                    Err(stale_error(current.as_ref()))
                };
                assert_eq!(
                    reply_answer(&reply),
                    want,
                    "offset {offset} against {expected_base}"
                );
            }
        })
        .await
        .unwrap();
    }

    /// Content over the write cap is refused with the standalone text before
    /// the adapter sees it; content of exactly the cap reaches the adapter.
    #[tokio::test]
    async fn hosted_write_over_the_cap_never_reaches_the_adapter() {
        let cap = tools::WRITE_FILE_CONTENT_CAP_BYTES;
        let stub = Arc::new(StubHosted::writes(|_| Ok(written(None, None))));
        let server = hosted_server(&stub);
        let over = write_hosted(&server, "big.md", &"x".repeat(cap + 1)).await;
        let calls_over = stub.calls().len();
        let at_cap = write_hosted(&server, "big.md", &"x".repeat(cap)).await;
        assert_eq!(
            over,
            Err(tool_error(
                &format!(
                    "tool error: write_file: content {} bytes exceeds {cap} byte cap",
                    cap + 1
                ),
                None
            ))
        );
        assert_eq!(calls_over, 0, "content over the cap reached the adapter");
        assert_eq!(at_cap, Ok(json!({"path": "big.md", "bytes_written": cap})));
        let calls = stub.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].content().len(), cap);
    }

    /// A cancel that arrives while the adapter works reaches the adapter's
    /// flag at once, and the call still answers how the adapter settled: a
    /// write that landed is reported, while an ordinary failure answers as
    /// cancelled.
    #[tokio::test]
    async fn hosted_cancel_mid_call_reaches_the_adapter_flag() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let stub = Arc::new(
                StubHosted::new(
                    |_| {
                        Err(Box::new(HostedTextError::Other(LlmError::Io(
                            MARKER.into(),
                        ))))
                    },
                    |call| Ok(written(None, Some(clean_base(call.path())))),
                )
                .park_reads()
                .park_writes(Park::Issued),
            );
            let mut wire = Wire::open(hosted_server(&stub), Framing::Newline).await;
            let mut outcomes = Vec::new();
            for (index, (name, arguments)) in [
                (
                    "write_file",
                    json!({"path": "notes/a.md", "content": "landed"}),
                ),
                ("read_file", json!({"path": "notes/a.md"})),
            ]
            .into_iter()
            .enumerate()
            {
                let id = wire.start(name, arguments).await;
                let parked = stub.wait_parked(index + 1).await;
                wire.cancel(id).await;
                let flagged = parked && wait_set(&stub.flag(index)).await;
                stub.release_one();
                let reply = wire.recv().await;
                outcomes.push((name, id, flagged, reply));
            }
            stub.release_all();
            let landed = base_json(&clean_base("notes/a.md"));
            let expected = [
                Ok(json!({"path": "notes/a.md", "bytes_written": 6, "applied_base": landed})),
                Err(tool_error("request cancelled", None)),
            ];
            for ((name, id, flagged, reply), expected) in outcomes.into_iter().zip(expected) {
                assert!(
                    flagged,
                    "{name}: the cancel did not reach the adapter's flag"
                );
                assert_eq!(reply["id"], id, "{name}: {reply}");
                assert_eq!(reply_answer(&reply), expected, "{name}");
            }
            assert_eq!(stub.issued(), 1);
        })
        .await
        .unwrap();
    }

    /// A dropped request sets the adapter's flag before the adapter's future
    /// drops, so an adapter that owns a mutation sees the cancel as it lets
    /// go of the wait.
    #[tokio::test]
    async fn dropping_a_hosted_request_sets_the_flag_before_the_adapter_future_drops() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let stub =
                Arc::new(StubHosted::reads(|_| Ok(page("page", 4, None, None))).park_reads());
            let server = hosted_server(&stub);
            let context = request_context();
            let token = context.ct.clone();
            let request = tokio::spawn(async move {
                let params = ReadFileParams {
                    path: "notes/a.md".into(),
                    offset: None,
                    expected_base: None,
                };
                server.read_file(Parameters(params), context).await
            });
            let parked = stub.wait_parked(1).await;
            request.abort();
            let joined = request.await;
            stub.release_all();
            assert!(parked, "the adapter never parked");
            assert!(joined.unwrap_err().is_cancelled());
            assert!(
                !token.is_cancelled(),
                "the token must not stand in for the dropped future"
            );
            assert_eq!(
                stub.dropped(),
                vec![true],
                "the adapter future dropped before its flag was set"
            );
        })
        .await
        .unwrap();
    }

    /// A request cancelled before it is dispatched answers cancelled without
    /// the adapter ever being called.
    #[tokio::test]
    async fn a_cancelled_hosted_request_never_reaches_the_adapter() {
        let stub = Arc::new(StubHosted::new(
            |_| Ok(page("page", 4, None, None)),
            |_| Ok(written(None, None)),
        ));
        let server = hosted_server(&stub);
        let context = request_context();
        context.ct.cancel();
        let params = ReadFileParams {
            path: "notes/a.md".into(),
            offset: None,
            expected_base: None,
        };
        let read = decoded(server.read_file(Parameters(params), context).await);
        let context = request_context();
        context.ct.cancel();
        let params = WriteFileParams {
            path: "notes/a.md".into(),
            content: "must not land".into(),
            expected_mtime_ns: None,
            expected_base: None,
        };
        let write = decoded(server.write_file(Parameters(params), context).await);
        assert_eq!(read, Err(tool_error("request cancelled", None)));
        assert_eq!(write, Err(tool_error("request cancelled", None)));
        assert!(stub.calls().is_empty(), "{:?}", stub.calls());
        assert_eq!(stub.issued(), 0);
    }

    /// A hosted call polls its adapter on the request's task: with the only
    /// thread of the blocking pool held, a hosted read and write still
    /// answer.
    #[test]
    fn a_hosted_call_takes_no_thread_of_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let stub = Arc::new(StubHosted::new(
            |_| Ok(page("page", 4, None, None)),
            |_| Ok(written(None, None)),
        ));
        let server = hosted_server(&stub);
        // A failing test drops the sender, which ends the blocking job's wait.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let outcome = runtime.block_on(async {
            let (holding, held) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = holding.send(());
                let _ = released.recv_timeout(Duration::from_secs(30));
            });
            let occupied = tokio::time::timeout(Duration::from_secs(5), held)
                .await
                .is_ok_and(|held| held.is_ok());
            // A second blocking job cannot start while the first holds the
            // only thread.
            let full = tokio::time::timeout(
                Duration::from_millis(200),
                tokio::task::spawn_blocking(|| ()),
            )
            .await
            .is_err();
            let read = tokio::time::timeout(
                Duration::from_secs(5),
                read_hosted(&server, "notes/a.md", None),
            )
            .await
            .map(|answer| answer.is_ok());
            let write = tokio::time::timeout(
                Duration::from_secs(5),
                write_hosted(&server, "notes/a.md", "text"),
            )
            .await
            .map(|answer| answer.is_ok());
            let _ = release.send(());
            let _ = tokio::time::timeout(Duration::from_secs(5), blocker).await;
            (occupied, full, read, write)
        });
        runtime.shutdown_background();
        assert_eq!(
            outcome,
            (true, true, Ok(true), Ok(true)),
            "(the blocking job held the only thread, the pool was full, the read answered, the write answered)"
        );
    }

    /// Each adapter outcome answers -32603 with its fixed message and exactly
    /// its data object over either framing, and nothing an adapter error or
    /// a base could carry from the host reaches the client: a base that
    /// fails the lineage checks degrades to null, to a refused page, or to a
    /// success without it.
    #[tokio::test]
    async fn hosted_errors_answer_allowlisted_codes_and_no_host_path() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let stub = Arc::new(StubHosted::new(
                |call| match call.path() {
                    "rows/page-unsafe.md" => Ok(page("page", 4, Some(T), Some(unsafe_base()))),
                    path => Err(row_error(path)),
                },
                |call| match call.path() {
                    "rows/written-unsafe.md" => Ok(written(Some(T), Some(unsafe_base()))),
                    path => Err(row_error(path)),
                },
            ));
            let mut outcomes = Vec::new();
            for framing in [Framing::Newline, Framing::ContentLength] {
                let mut wire = Wire::open(hosted_server(&stub), framing).await;
                for row in error_rows() {
                    let mut calls =
                        vec![("write_file", json!({"path": row.path, "content": "text"}))];
                    if row.on_read {
                        calls.push(("read_file", json!({"path": row.path})));
                    }
                    for (tool, arguments) in calls {
                        let reply = wire.call(tool, arguments).await;
                        outcomes.push((framing, tool, row.path, reply, Err(row.answer.clone())));
                    }
                }
                let reply = wire
                    .call("read_file", json!({"path": "rows/page-unsafe.md"}))
                    .await;
                let refused = Err(tool_error("workspace operation failed", None));
                outcomes.push((framing, "read_file", "rows/page-unsafe.md", reply, refused));
                let reply = wire
                    .call(
                        "write_file",
                        json!({"path": "rows/written-unsafe.md", "content": "text"}),
                    )
                    .await;
                let landed = Ok(json!({"path": "rows/written-unsafe.md", "bytes_written": 4}));
                outcomes.push((
                    framing,
                    "write_file",
                    "rows/written-unsafe.md",
                    reply,
                    landed,
                ));
            }
            for (framing, tool, path, reply, expected) in outcomes {
                assert!(
                    !reply.to_string().contains(MARKER_TOKEN),
                    "{framing:?} {tool} {path} leaked a host path: {reply}"
                );
                assert_eq!(reply_answer(&reply), expected, "{framing:?} {tool} {path}");
            }
        })
        .await
        .unwrap();
    }

    /// Run a hosted call on its own task, cancel its request once the adapter
    /// parks it, and release the adapter once the cancel reached its flag or
    /// 1 s passed. Returns whether the flag was set by then, and the answer.
    async fn cancel_parked<F, Fut>(stub: &StubHosted, start: F) -> (bool, Result<Value, Value>)
    where
        F: FnOnce(RequestContext<RoleServer>) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<String, ErrorData>> + Send + 'static,
    {
        let index = stub.calls().len();
        let parked = stub.parked();
        let context = request_context();
        let token = context.ct.clone();
        let request = tokio::spawn(start(context));
        let parked = stub.wait_parked(parked + 1).await;
        token.cancel();
        let flagged = parked && wait_set(&stub.flag(index)).await;
        stub.release_one();
        let answer = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("the released call answers")
            .expect("the call's task ends");
        (flagged, decoded(answer))
    }

    /// A typed outcome states what happened, so a request cancelled before
    /// the adapter reports it still answers that outcome and its data.
    #[tokio::test]
    async fn hosted_typed_errors_pass_through_a_cancelled_request() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let stub = Arc::new(
                StubHosted::new(
                    |call| Err(row_error(call.path())),
                    |call| Err(row_error(call.path())),
                )
                .park_reads()
                .park_writes(Park::Issued),
            );
            let server = hosted_server(&stub);
            let mut outcomes = Vec::new();
            for row in error_rows()
                .into_iter()
                .filter(|row| row.answer.get("data").is_some())
            {
                let path = row.path;
                let writer = server.clone();
                let write = cancel_parked(&stub, move |context| async move {
                    let params = WriteFileParams {
                        path: path.into(),
                        content: "landed".into(),
                        expected_mtime_ns: None,
                        expected_base: None,
                    };
                    writer.write_file(Parameters(params), context).await
                })
                .await;
                outcomes.push(("write_file", path, write, row.answer.clone()));
                if row.on_read {
                    let reader = server.clone();
                    let read = cancel_parked(&stub, move |context| async move {
                        let params = ReadFileParams {
                            path: path.into(),
                            offset: None,
                            expected_base: None,
                        };
                        reader.read_file(Parameters(params), context).await
                    })
                    .await;
                    outcomes.push(("read_file", path, read, row.answer));
                }
            }
            stub.release_all();
            assert_eq!(outcomes.len(), 12, "every typed row ran on its tools");
            for (tool, path, (flagged, answer), expected) in outcomes {
                assert!(
                    flagged,
                    "{tool} {path}: the cancel did not reach the adapter's flag"
                );
                assert_eq!(answer, Err(expected), "{tool} {path}");
            }
        })
        .await
        .unwrap();
    }

    /// `form` with the member at `pointer` set to `value`, or removed for
    /// `None`.
    fn edited(form: &Value, pointer: &str, value: Option<Value>) -> Value {
        let mut form = form.clone();
        let (parent, key) = pointer.rsplit_once('/').expect("a JSON pointer");
        let members = form
            .pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .unwrap_or_else(|| panic!("no object at {parent}"));
        match value {
            Some(value) => {
                members.insert(key.to_owned(), value);
            }
            None => {
                members.remove(key);
            }
        }
        form
    }

    /// A base decodes only as an object of exactly its members, each of its
    /// type and within its rules, and every refusal is a fixed text that
    /// names a field and never the value; on the wire it is a parameter
    /// error on a hosted and a standalone server alike.
    #[tokio::test]
    async fn hosted_base_decoding_is_strict() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let base = clean_base("notes/a.md");
            let form = base_json(&base);
            let decode = |form: &Value| {
                serde_json::from_value::<HostedBase>(form.clone())
                    .map_err(|error| error.to_string())
            };
            assert_eq!(decode(&form), Ok(base.clone()));
            assert_eq!(
                decode(&serde_json::to_value(base.clone()).unwrap()),
                Ok(base)
            );

            // An omitted or null nullable member reads as None.
            let no_version = HostedCheckpoint {
                version: None,
                ..clean_checkpoint()
            };
            let no_time = HostedCheckpoint {
                mtime_ns: None,
                ..clean_checkpoint()
            };
            for (form, read) in [
                (
                    edited(&form, "/checkpoint", None),
                    hosted_base("notes/a.md", E1, None),
                ),
                (
                    edited(&form, "/checkpoint", Some(Value::Null)),
                    hosted_base("notes/a.md", E1, None),
                ),
                (
                    edited(&form, "/checkpoint/version", None),
                    hosted_base("notes/a.md", E1, Some(no_version.clone())),
                ),
                (
                    edited(&form, "/checkpoint/version", Some(Value::Null)),
                    hosted_base("notes/a.md", E1, Some(no_version)),
                ),
                (
                    edited(&form, "/checkpoint/mtime_ns", None),
                    hosted_base("notes/a.md", E1, Some(no_time.clone())),
                ),
                (
                    edited(&form, "/checkpoint/mtime_ns", Some(Value::Null)),
                    hosted_base("notes/a.md", E1, Some(no_time)),
                ),
            ] {
                assert_eq!(decode(&form), Ok(read), "{form}");
            }

            let checkpoint = &form["checkpoint"];
            let as_array = json!([H, T.to_string(), 42, sha256_hex()]);
            let malformed = [
                (
                    edited(&form, "/extra", Some(json!(1))),
                    "expected_base: unknown key",
                ),
                (
                    edited(&form, "/checkpoint/extra", Some(json!(1))),
                    "expected_base: unknown key",
                ),
                (
                    json!(["notes/a.md", E1, H, checkpoint]),
                    "expected_base: expected an object",
                ),
                (json!("notes/a.md"), "expected_base: expected an object"),
                (json!(7), "expected_base: expected an object"),
                (
                    edited(&form, "/checkpoint", Some(as_array.clone())),
                    "expected_base: invalid checkpoint",
                ),
                (
                    edited(&form, "/checkpoint", Some(json!("clean"))),
                    "expected_base: invalid checkpoint",
                ),
                (
                    edited(&form, "/checkpoint", Some(json!(true))),
                    "expected_base: invalid checkpoint",
                ),
                (edited(&form, "/path", None), "expected_base: missing path"),
                (
                    edited(&form, "/epoch", None),
                    "expected_base: missing epoch",
                ),
                (
                    edited(&form, "/version", None),
                    "expected_base: missing version",
                ),
                (
                    edited(&form, "/checkpoint/size", None),
                    "expected_base: missing checkpoint.size",
                ),
                (
                    edited(&form, "/checkpoint/sha256", None),
                    "expected_base: missing checkpoint.sha256",
                ),
                (
                    edited(&form, "/path", Some(json!(5))),
                    "expected_base: invalid path",
                ),
                (
                    edited(&form, "/epoch", Some(json!(123))),
                    "expected_base: invalid epoch",
                ),
                (
                    edited(&form, "/epoch", Some(json!(E1.to_uppercase()))),
                    "expected_base: invalid epoch",
                ),
                (
                    edited(&form, "/version", Some(json!("7"))),
                    "expected_base: invalid version",
                ),
                (
                    edited(&form, "/version", Some(json!(-1))),
                    "expected_base: invalid version",
                ),
                (
                    edited(&form, "/version", Some(json!(7.0))),
                    "expected_base: invalid version",
                ),
                (
                    edited(&form, "/checkpoint/version", Some(json!("7"))),
                    "expected_base: invalid checkpoint.version",
                ),
                (
                    edited(&form, "/checkpoint/version", Some(json!(-1))),
                    "expected_base: invalid checkpoint.version",
                ),
                (
                    edited(&form, "/checkpoint/mtime_ns", Some(json!(T))),
                    "expected_base: invalid checkpoint.mtime_ns",
                ),
                (
                    edited(&form, "/checkpoint/size", Some(json!("42"))),
                    "expected_base: invalid checkpoint.size",
                ),
                (
                    edited(&form, "/checkpoint/size", Some(json!(42.5))),
                    "expected_base: invalid checkpoint.size",
                ),
                (
                    edited(&form, "/checkpoint/sha256", Some(json!(5))),
                    "expected_base: invalid checkpoint.sha256",
                ),
            ];
            for (form, text) in &malformed {
                assert_eq!(decode(form), Err(text.to_string()), "{form}");
            }
            // A checkpoint decoded on its own answers a non-object as the
            // base decoder answers one, while a non-object checkpoint member
            // of a base names the member, as above.
            for alone in [as_array, json!("clean"), json!(7)] {
                assert_eq!(
                    serde_json::from_value::<HostedCheckpoint>(alone.clone())
                        .map_err(|error| error.to_string()),
                    Err("expected_base: expected an object".to_owned()),
                    "{alone}"
                );
            }
            assert_eq!(
                serde_json::from_value::<HostedCheckpoint>(checkpoint.clone())
                    .map_err(|error| error.to_string()),
                Ok(clean_checkpoint())
            );

            let stub = Arc::new(StubHosted::new(
                |_| Ok(page("page", 4, None, None)),
                |_| Ok(written(None, None)),
            ));
            let (_cfg, _root, standalone) = fixture();
            let mut replies = Vec::new();
            for (which, server) in [("hosted", hosted_server(&stub)), ("standalone", standalone)] {
                let mut wire = Wire::open(server, Framing::Newline).await;
                for (form, text) in &malformed {
                    for (tool, mut arguments) in [
                        ("read_file", json!({"path": "notes/a.md"})),
                        ("write_file", json!({"path": "notes/a.md", "content": "x"})),
                    ] {
                        arguments["expected_base"] = form.clone();
                        let reply = wire.call(tool, arguments).await;
                        replies.push((which, tool, form, *text, reply));
                    }
                }
            }
            for (which, tool, form, text, reply) in replies {
                assert_eq!(
                    reply_answer(&reply),
                    Err(json!({"code": -32602,
                        "message": format!("failed to deserialize parameters: {text}")})),
                    "{which} {tool} {form}"
                );
            }
            assert!(
                stub.calls().is_empty(),
                "a malformed base reached the adapter: {:?}",
                stub.calls()
            );

            // The outer null reads as an absent base.
            let mut wire = Wire::open(hosted_server(&stub), Framing::Newline).await;
            let read = wire
                .call(
                    "read_file",
                    json!({"path": "notes/a.md", "expected_base": null}),
                )
                .await;
            let write = wire
                .call(
                    "write_file",
                    json!({"path": "notes/a.md", "content": "x", "expected_base": null}),
                )
                .await;
            assert_eq!(
                reply_answer(&read),
                Ok(json!({"path": "notes/a.md", "content": "page", "size": 4}))
            );
            assert_eq!(
                reply_answer(&write),
                Ok(json!({"path": "notes/a.md", "bytes_written": 1}))
            );
            assert_eq!(
                stub.calls(),
                vec![
                    StubCall::Read {
                        path: "notes/a.md".into(),
                        offset: 0,
                        expected_base: None,
                    },
                    StubCall::Write {
                        path: "notes/a.md".into(),
                        content: "x".into(),
                        expected_base: None,
                        expected_mtime_ns: None,
                    },
                ]
            );
        })
        .await
        .unwrap();
    }

    /// The epoch is a 32-digit string compared whole: it crosses every answer
    /// and both decoders unchanged, and two epochs that share their low half
    /// still differ.
    #[tokio::test]
    async fn hosted_epoch_is_the_full_32_hex_string() {
        tokio::time::timeout(Duration::from_secs(10), async {
            fn at(epoch: &str) -> HostedBase {
                hosted_base("notes/a.md", epoch, Some(clean_checkpoint()))
            }
            let stub = Arc::new(StubHosted::new(
                |call| {
                    let epoch = if call.offset() == 0 { E1 } else { E2 };
                    Ok(page("page", call.offset() + 4, None, Some(at(epoch))))
                },
                |call| match call.content() {
                    "stale" => Err(Box::new(HostedTextError::Stale {
                        current_base: Some(at(E1)),
                    })),
                    "unflushed" => Err(Box::new(HostedTextError::Unflushed {
                        applied_base: Some(at(E1)),
                    })),
                    _ => Ok(written(None, Some(at(E1)))),
                },
            ));
            let mut wire = Wire::open(hosted_server(&stub), Framing::Newline).await;
            let e1 = base_json(&at(E1));
            let e2 = base_json(&at(E2));
            let mut short = e1.clone();
            short["epoch"] = json!(&E1[..31]);
            let mut replies = Vec::new();
            for (tool, arguments) in [
                ("read_file", json!({"path": "notes/a.md", "expected_base": e1})),
                (
                    "write_file",
                    json!({"path": "notes/a.md", "content": "write", "expected_base": e1}),
                ),
                ("write_file", json!({"path": "notes/a.md", "content": "stale"})),
                ("write_file", json!({"path": "notes/a.md", "content": "unflushed"})),
                (
                    "read_file",
                    json!({"path": "notes/a.md", "offset": 1, "expected_base": e2}),
                ),
                (
                    "read_file",
                    json!({"path": "notes/a.md", "offset": 1, "expected_base": e1}),
                ),
                ("read_file", json!({"path": "notes/a.md", "expected_base": short})),
            ] {
                replies.push(reply_answer(&wire.call(tool, arguments).await));
            }
            assert_eq!(
                replies,
                vec![
                    Ok(json!({"path": "notes/a.md", "content": "page", "size": 4, "base": e1})),
                    Ok(json!({"path": "notes/a.md", "bytes_written": 5, "applied_base": e1})),
                    Err(stale_error(Some(&at(E1)))),
                    Err(unflushed_error(Some(&at(E1)))),
                    Ok(json!({"path": "notes/a.md", "content": "page", "size": 5, "base": e2})),
                    Err(stale_error(Some(&at(E2)))),
                    Err(json!({"code": -32602,
                        "message": "failed to deserialize parameters: expected_base: invalid epoch"})),
                ]
            );
            let handed: Vec<Option<HostedBase>> = stub
                .calls()
                .into_iter()
                .map(|call| match call {
                    StubCall::Read { expected_base, .. } | StubCall::Write { expected_base, .. } => {
                        expected_base
                    }
                })
                .collect();
            assert_eq!(
                handed,
                vec![
                    Some(at(E1)),
                    Some(at(E1)),
                    None,
                    None,
                    Some(at(E2)),
                    Some(at(E1)),
                ]
            );
        })
        .await
        .unwrap();
    }

    /// Once the token fires, the next poll sets the adapter's flag before the
    /// adapter runs again, so an adapter released at its issue point in the
    /// same instant refuses rather than issues. A select that picked its
    /// branch at random would pass one request about half the time, so the
    /// scenario runs on 64 fresh requests.
    #[tokio::test]
    async fn ready_cancellation_wins_before_issue() {
        for round in 0..64 {
            ready_cancellation_round(round);
        }
    }

    fn ready_cancellation_round(round: usize) {
        let stub =
            Arc::new(StubHosted::writes(|_| Ok(written(None, None))).park_writes(Park::Issue));
        let server = hosted_server(&stub);
        let context = request_context();
        let ct = context.ct.clone();
        let params = WriteFileParams {
            path: "notes/a.md".into(),
            content: "must not land".into(),
            expected_mtime_ns: None,
            expected_base: None,
        };
        let mut request = Box::pin(server.write_file(Parameters(params), context));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut answer = None;
        // Only this loop polls the request, so the adapter runs only here.
        for _ in 0..100 {
            if stub.parked() > 0 {
                break;
            }
            if let std::task::Poll::Ready(early) =
                std::future::Future::poll(request.as_mut(), &mut cx)
            {
                answer = Some(early);
                break;
            }
        }
        let parked = stub.parked() == 1;
        // The token fires and the adapter is released with no poll between,
        // so the next poll finds both ready at once.
        ct.cancel();
        stub.release_one();
        for _ in 0..100 {
            if answer.is_some() {
                break;
            }
            if let std::task::Poll::Ready(settled) =
                std::future::Future::poll(request.as_mut(), &mut cx)
            {
                answer = Some(settled);
            }
        }
        stub.release_all();
        drop(request);
        assert!(
            parked,
            "round {round}: the adapter never waited at its issue point"
        );
        assert_eq!(
            answer.map(decoded),
            Some(Err(tool_error("request cancelled", None))),
            "round {round}"
        );
        assert_eq!(
            stub.issued(),
            0,
            "round {round}: the adapter issued after the cancel"
        );
        assert_eq!(stub.issue_flags(), vec![true], "round {round}");
    }

    /// An adapter's `Tool` and `WriteTooLarge` errors carry free text, so a
    /// hosted server answers them with fixed text and numbers only, while the
    /// errors chan-llm builds itself keep the standalone text.
    #[tokio::test]
    async fn hosted_free_text_errors_answer_fixed_text() {
        tokio::time::timeout(Duration::from_secs(30), async {
            fn free_text(path: &str) -> Box<HostedTextError> {
                Box::new(match path {
                    "free/tool.md" => {
                        HostedTextError::Other(LlmError::Tool(format!("cannot open {MARKER}")))
                    }
                    _ => HostedTextError::Other(LlmError::WriteTooLarge {
                        kind: MARKER.into(),
                        size: 3_000_000,
                        limit: 2_097_152,
                    }),
                })
            }
            let stub = Arc::new(StubHosted::new(
                |call| Err(free_text(call.path())),
                |call| Err(free_text(call.path())),
            ));
            let (_cfg, _root, standalone) = fixture();
            let cap = tools::WRITE_FILE_CONTENT_CAP_BYTES;
            let over = "x".repeat(cap + 1);
            let cap_text = format!(
                "tool error: write_file: content {} bytes exceeds {cap} byte cap",
                cap + 1
            );
            let mut outcomes = Vec::new();
            for framing in [Framing::Newline, Framing::ContentLength] {
                let mut hosted = Wire::open(hosted_server(&stub), framing).await;
                for (path, message) in [
                    ("free/tool.md", "tool error: request refused"),
                    (
                        "free/too-large.md",
                        "write too large: 3000000 bytes exceeds 2097152 byte cap",
                    ),
                ] {
                    for (tool, arguments) in [
                        ("read_file", json!({"path": path})),
                        ("write_file", json!({"path": path, "content": "text"})),
                    ] {
                        let reply = hosted.call(tool, arguments).await;
                        outcomes.push((framing, "hosted", tool, path, reply, message.to_owned()));
                    }
                }
                let reply = hosted
                    .call(
                        "write_file",
                        json!({"path": "free/big.md", "content": over}),
                    )
                    .await;
                outcomes.push((
                    framing,
                    "hosted",
                    "write_file",
                    "free/big.md",
                    reply,
                    cap_text.clone(),
                ));
                let mut alone = Wire::open(standalone.clone(), framing).await;
                let reply = alone
                    .call("write_file", json!({"path": "big.md", "content": over}))
                    .await;
                outcomes.push((
                    framing,
                    "standalone",
                    "write_file",
                    "big.md",
                    reply,
                    cap_text.clone(),
                ));
            }
            for (framing, which, tool, path, reply, message) in outcomes {
                assert!(
                    !reply.to_string().contains(MARKER_TOKEN),
                    "{framing:?} {which} {tool} {path} leaked a host path: {reply}"
                );
                assert_eq!(
                    reply_answer(&reply),
                    Err(tool_error(&message, None)),
                    "{framing:?} {which} {tool} {path}"
                );
            }
            assert!(
                stub.calls().iter().all(|call| call.content().len() <= cap),
                "content over the cap reached the adapter"
            );
        })
        .await
        .unwrap();
    }
}

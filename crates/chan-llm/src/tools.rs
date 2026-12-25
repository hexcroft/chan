// Workspace tool dispatch for external agents connected through MCP.
//
// Standard tools exposed as named schemas by MCP hosts:
//
//   read_file(path, offset?, expected_base?) -> { path, content, size, mtime_ns?, next_offset?, base? }
//   write_file(path, ..., expected_base?) -> { path, bytes_written, mtime_ns?, applied_base? }
//   list_files(prefix?)   -> { entries, count, total }
//   resolve_path(path)    -> physical path metadata
//   workspace_search(...) -> bounded search and graph traversal
//   repo_report(...)      -> code/content report
//
// Content tools route through `chan_workspace::Workspace` so the filesystem
// invariants (path sandbox, special-file refusal, atomic writes)
// apply automatically. `resolve_path` is metadata only: it reveals
// the real path behind a public chan path when a shell tool needs a
// cwd, but does not read or write content. Writes apply immediately;
// the calling agent decides when to request confirmation before writes.
//
// `base`, `applied_base` and `expected_base` exist only on a hosted chan server, whose text adapter answers `read_file` and `write_file` in `mcp`. This facade has no document lineage, so it refuses a supplied `expected_base` instead of ignoring a precondition it cannot verify.

use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chan_workspace::{
    Workspace, WorkspaceRelationshipKind, WorkspaceSearchDomain, WorkspaceSearchRequest,
    WorkspaceSelector, WorkspaceSelectorKind, WorkspaceTraversalDirection,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::error::{LlmError, Result};

/// Cap on how much of a file `read_file` reads and answers. 256 KiB is
/// roughly 250k chars of English, well past any realistic single-shot
/// read for agent reasoning, and a tiny fraction of any frontier
/// model's context window. A larger file is read only up to the cap,
/// cut back to a character boundary, and answered as truncated with the
/// size of the whole text (from its stat on a standalone server), so the
/// model can request the next page.
/// Without the cap, a misnamed binary or a runaway pasted-image markdown
/// can bloat the next turn's request body and the user's token bill.
pub const READ_FILE_CAP_BYTES: usize = 256 * 1024;

/// Soft cap on `list_files` entries. The workspace layer caps the walk
/// at 500k; this layer caps the slice we hand to the model at a
/// number that fits a model's context plus leaves room for the
/// rest of the conversation. 2k entries renders as a few hundred
/// KB of JSON which is already pushing it; past this we truncate
/// and tell the model to narrow with the `prefix` arg.
pub const LIST_FILES_CAP_ENTRIES: usize = 2_000;

/// Cap on per-file rows returned by `repo_report` when
/// `include_files = true`. The roll-ups and COCOMO summary stay
/// intact; only the `files` array is truncated past this point. A
/// workspace with ~200 files of code already produces ~50 KB of JSON
/// per call, which is the budget we're willing to spend on a
/// single tool response. The agent narrows with `prefix` or
/// `paths` if it needs more detail.
pub const REPO_REPORT_FILES_CAP: usize = 200;

/// Flat 2 MiB cap on the `content` arg of `write_file`, for new and existing files.
///
/// Enforced at dispatch before chan-workspace's path checks, parent-directory creation and temporary-file setup. Unlike `chan_workspace::semantic_write_budget`, it grants no larger budget to an existing file.
pub const WRITE_FILE_CONTENT_CAP_BYTES: usize = 2 * 1024 * 1024;

/// Largest integer a JSON number carries exactly through any reader (2^53 - 1), and the bound on a hosted base's versions and checkpoint size.
///
/// It equals the version cap of chan-server's document lineage, so every base the server mints fits, and an agent that parses JSON numbers as doubles reads each one back unchanged.
pub(crate) const MAX_SAFE: u64 = (1 << 53) - 1;

/// Text of the refusal a server without document lineage answers to a supplied `expected_base`.
const EXPECTED_BASE_REFUSAL: &str = "expected_base needs a hosted chan server; omit it";

/// Schema description of `read_file`'s `expected_base`, the same text as the MCP parameter's.
const READ_EXPECTED_BASE_DOC: &str = "Hosted chan servers only: the `base` of an earlier page of this path, to read a later page of the same version. Standalone servers refuse it.";

/// Schema description of `write_file`'s `expected_base`, the same text as the MCP parameter's.
const WRITE_EXPECTED_BASE_DOC: &str = "Hosted chan servers only: the `base` from your last read_file of this path; the write applies only while it is current. Standalone servers refuse it.";

/// The version of a document a hosted chan server read a page from or applied a write to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct HostedBase {
    /// Canonical workspace path of the document.
    pub path: String,
    /// History id of the document: 32 lowercase hex digits.
    #[schemars(regex(pattern = r"^[0-9a-f]{32}$"))]
    pub epoch: String,
    /// Version of the document within its history.
    #[schemars(range(max = MAX_SAFE))]
    pub version: u64,
    /// The file last proved on disk for this history, or null when none is.
    pub checkpoint: Option<HostedCheckpoint>,
}

/// A file a hosted chan server proved on disk for a document history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct HostedCheckpoint {
    /// Version the file holds, or null when it holds no version of the history.
    #[schemars(range(max = MAX_SAFE))]
    pub version: Option<u64>,
    /// The file's modification time in nanoseconds as a decimal string, or null.
    pub mtime_ns: Option<String>,
    /// The file's size in bytes.
    #[schemars(range(max = MAX_SAFE))]
    pub size: u64,
    /// SHA-256 of the file's bytes: 64 lowercase hex digits.
    #[schemars(regex(pattern = r"^[0-9a-f]{64}$"))]
    pub sha256: String,
}

impl HostedBase {
    /// Name the first field that breaks the rules chan-server's lineage holds its own bases to, so a base it could not have minted never crosses the MCP boundary in either direction.
    pub(crate) fn check(&self) -> std::result::Result<(), &'static str> {
        if !canonical_rel_path(&self.path) {
            return Err("path");
        }
        if !lower_hex(&self.epoch, 32) {
            return Err("epoch");
        }
        if self.version > MAX_SAFE {
            return Err("version");
        }
        match &self.checkpoint {
            Some(checkpoint) => checkpoint.check(self.version),
            None => Ok(()),
        }
    }

    fn decode(mut fields: serde_json::Map<String, Json>) -> std::result::Result<Self, BaseError> {
        refuse_unknown_keys(&fields, &["path", "epoch", "version", "checkpoint"])?;
        require_keys(
            &fields,
            &[("path", "path"), ("epoch", "epoch"), ("version", "version")],
        )?;
        let path = take_string(&mut fields, "path", "path")?;
        let epoch = take_string(&mut fields, "epoch", "epoch")?;
        let version = take_u64(&mut fields, "version", "version")?;
        let checkpoint = match fields.remove("checkpoint") {
            None | Some(Json::Null) => None,
            Some(Json::Object(checkpoint)) => Some(HostedCheckpoint::decode(checkpoint)?),
            Some(_) => return Err(BaseError::Invalid("checkpoint")),
        };
        let base = HostedBase {
            path,
            epoch,
            version,
            checkpoint,
        };
        base.check().map_err(BaseError::Invalid)?;
        Ok(base)
    }
}

impl HostedCheckpoint {
    /// The checkpoint rules against `head`, the version of the base that carries it.
    fn check(&self, head: u64) -> std::result::Result<(), &'static str> {
        if self.version.is_some_and(|version| version > head) {
            return Err("checkpoint.version");
        }
        if self
            .mtime_ns
            .as_deref()
            .is_some_and(|mtime_ns| !canonical_mtime_ns(mtime_ns))
        {
            return Err("checkpoint.mtime_ns");
        }
        if self.size > MAX_SAFE {
            return Err("checkpoint.size");
        }
        if !lower_hex(&self.sha256, 64) {
            return Err("checkpoint.sha256");
        }
        Ok(())
    }

    fn decode(mut fields: serde_json::Map<String, Json>) -> std::result::Result<Self, BaseError> {
        refuse_unknown_keys(&fields, &["version", "mtime_ns", "size", "sha256"])?;
        require_keys(
            &fields,
            &[("size", "checkpoint.size"), ("sha256", "checkpoint.sha256")],
        )?;
        Ok(HostedCheckpoint {
            version: take_nullable_u64(&mut fields, "version", "checkpoint.version")?,
            mtime_ns: take_nullable_string(&mut fields, "mtime_ns", "checkpoint.mtime_ns")?,
            size: take_u64(&mut fields, "size", "checkpoint.size")?,
            sha256: take_string(&mut fields, "sha256", "checkpoint.sha256")?,
        })
    }
}

// Both structs decode by hand from a JSON object: a derived impl would also read a positional array and answer serde's own texts, which can echo the caller's value, while these answer fixed texts that name only the field.
impl<'de> Deserialize<'de> for HostedBase {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let decoded = match serde_json::Map::<String, Json>::deserialize(deserializer) {
            Ok(fields) => HostedBase::decode(fields),
            Err(_) => Err(BaseError::NotObject),
        };
        decoded.map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for HostedCheckpoint {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let decoded = match serde_json::Map::<String, Json>::deserialize(deserializer) {
            Ok(fields) => HostedCheckpoint::decode(fields).and_then(|checkpoint| {
                // Alone, a checkpoint has no head to bound its version, and no head exceeds `MAX_SAFE`.
                checkpoint.check(MAX_SAFE).map_err(BaseError::Invalid)?;
                Ok(checkpoint)
            }),
            Err(_) => Err(BaseError::NotObject),
        };
        decoded.map_err(serde::de::Error::custom)
    }
}

/// Why a hosted base failed to decode. Every text names a field and never a value, so a refused base echoes nothing the caller sent.
enum BaseError {
    NotObject,
    UnknownKey,
    Missing(&'static str),
    Invalid(&'static str),
}

impl fmt::Display for BaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BaseError::NotObject => f.write_str("expected_base: expected an object"),
            BaseError::UnknownKey => f.write_str("expected_base: unknown key"),
            BaseError::Missing(field) => write!(f, "expected_base: missing {field}"),
            BaseError::Invalid(field) => write!(f, "expected_base: invalid {field}"),
        }
    }
}

fn refuse_unknown_keys(
    fields: &serde_json::Map<String, Json>,
    known: &[&str],
) -> std::result::Result<(), BaseError> {
    if fields.keys().all(|key| known.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(BaseError::UnknownKey)
    }
}

fn require_keys(
    fields: &serde_json::Map<String, Json>,
    required: &[(&str, &'static str)],
) -> std::result::Result<(), BaseError> {
    match required.iter().find(|(key, _)| !fields.contains_key(*key)) {
        Some(&(_, field)) => Err(BaseError::Missing(field)),
        None => Ok(()),
    }
}

fn take_string(
    fields: &mut serde_json::Map<String, Json>,
    key: &str,
    field: &'static str,
) -> std::result::Result<String, BaseError> {
    match fields.remove(key) {
        Some(Json::String(text)) => Ok(text),
        _ => Err(BaseError::Invalid(field)),
    }
}

fn take_u64(
    fields: &mut serde_json::Map<String, Json>,
    key: &str,
    field: &'static str,
) -> std::result::Result<u64, BaseError> {
    fields
        .remove(key)
        .and_then(|value| value.as_u64())
        .ok_or(BaseError::Invalid(field))
}

fn take_nullable_u64(
    fields: &mut serde_json::Map<String, Json>,
    key: &str,
    field: &'static str,
) -> std::result::Result<Option<u64>, BaseError> {
    match fields.remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or(BaseError::Invalid(field)),
    }
}

fn take_nullable_string(
    fields: &mut serde_json::Map<String, Json>,
    key: &str,
    field: &'static str,
) -> std::result::Result<Option<String>, BaseError> {
    match fields.remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text)),
        Some(_) => Err(BaseError::Invalid(field)),
    }
}

/// Whether `path` is a workspace key exactly as chan spells one.
fn canonical_rel_path(path: &str) -> bool {
    // Unix reads `\a`, `C:x` and `a\..\b` as single names that `validate_rel` accepts, while Windows reads them as a root, a drive and a traversal. Refusing them here gives a base one meaning on every host. A backslash elsewhere is a literal character of a Unix name and stays.
    let bytes = path.as_bytes();
    if bytes.first() == Some(&b'\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return false;
    }
    if path
        .split(['/', '\\'])
        .any(|part| part == "." || part == "..")
    {
        return false;
    }
    // `validate_rel` strips a leading `/` and drops `.` and empty segments, and on Windows `rel_path_text` turns `\` into `/`: the exact round trip refuses every spelling either would rewrite.
    chan_workspace::fs_ops::validate_rel(path)
        .is_ok_and(|rel| chan_workspace::fs_ops::rel_path_text(&rel) == path)
}

fn lower_hex(text: &str, digits: usize) -> bool {
    text.len() == digits
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A non-negative i64 in the one decimal spelling lineage writes, so equal times compare equal as text.
fn canonical_mtime_ns(text: &str) -> bool {
    text.parse::<i64>()
        .is_ok_and(|mtime_ns| mtime_ns >= 0 && mtime_ns.to_string() == text)
}

/// Cut one `read_file` page of `text` from byte `offset`, as the bounded disk read cuts a page of a file holding the same bytes.
///
/// An offset at or past the end gives an empty page, and one inside a character fails with the disk read's error, naming the character's first byte. The page ends at most `READ_FILE_CAP_BYTES` past the up to three bytes before `offset` that the disk read spends finding the boundary, cut back to a character boundary when text follows, so a hosted page splits where a disk page would.
pub fn text_page(text: &str, offset: u64) -> Result<&str> {
    let len = text.len();
    if offset >= len as u64 {
        return Ok("");
    }
    // Below `len`, so it fits a usize.
    let offset = offset as usize;
    if !text.is_char_boundary(offset) {
        let mut first = offset;
        while !text.is_char_boundary(first) {
            first -= 1;
        }
        return Err(LlmError::from(chan_workspace::ChanError::Io(format!(
            "offset {offset} falls inside a UTF-8 character starting at byte {first}"
        ))));
    }
    let start = offset - offset.min(3);
    let mut end = len.min(start.saturating_add(READ_FILE_CAP_BYTES));
    if end < len {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    Ok(&text[offset..end])
}

/// Refuse `write_file` content over the flat tool cap, before a path check, a parent directory, a temporary file or a hosted adapter sees it.
pub(crate) fn check_write_cap(content: &str) -> Result<()> {
    if content.len() > WRITE_FILE_CONTENT_CAP_BYTES {
        return Err(LlmError::Tool(format!(
            "write_file: content {} bytes exceeds {} byte cap",
            content.len(),
            WRITE_FILE_CONTENT_CAP_BYTES
        )));
    }
    Ok(())
}

/// A `read_file` answer; only a hosted page carries `base`.
#[derive(Serialize)]
pub(crate) struct ReadFileAnswer {
    pub path: String,
    pub content: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<HostedBase>,
}

impl ReadFileAnswer {
    /// Answer `content`, the page of a `size`-byte text from `offset`, with the paging fields a model needs to ask for the next page.
    pub(crate) fn page(
        path: String,
        offset: u64,
        content: String,
        size: u64,
        mtime_ns: Option<i64>,
        base: Option<HostedBase>,
    ) -> Self {
        let next_offset = offset.saturating_add(content.len() as u64);
        let truncated = if offset == 0 {
            size > READ_FILE_CAP_BYTES as u64
        } else {
            next_offset < size
        };
        let note = truncated.then(|| {
            if offset == 0 {
                format!("file truncated to {READ_FILE_CAP_BYTES} bytes; full size {size}")
            } else {
                format!("file page at byte {offset} truncated; full size {size}")
            }
        });
        ReadFileAnswer {
            path,
            content,
            size,
            mtime_ns,
            truncated,
            next_offset: truncated.then_some(next_offset),
            note,
            base,
        }
    }
}

/// A `write_file` answer; only a hosted write carries `mtime_ns` and `applied_base`.
#[derive(Serialize)]
pub(crate) struct WriteFileAnswer {
    pub path: String,
    pub bytes_written: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_base: Option<HostedBase>,
}

/// Context the tools see. Owns an `Arc<Workspace>` so tool calls cross
/// thread boundaries cheaply, and the flag that stops a running tool.
#[derive(Clone)]
pub struct ToolContext {
    pub workspace: Arc<Workspace>,
    cancel: Arc<AtomicBool>,
}

/// Typed selector accepted by the LLM-facing workspace search tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceSearchSelector {
    pub kind: WorkspaceSearchSelectorKind,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSearchSelectorKind {
    File,
    Directory,
    Tag,
    Mention,
    Contact,
    Language,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSearchDomainParam {
    Content,
    File,
    Directory,
    Tag,
    Mention,
    Contact,
    Language,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSearchDirection {
    #[default]
    Auto,
    Out,
    In,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSearchRelationshipKind {
    Link,
    Tag,
    Mention,
    Language,
    Contains,
}

/// Canonical input for standard and MCP workspace-search dispatch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorkspaceSearchParams {
    pub query: Option<String>,
    pub from: Vec<WorkspaceSearchSelector>,
    pub domains: Vec<WorkspaceSearchDomainParam>,
    pub depth: Option<u8>,
    pub direction: WorkspaceSearchDirection,
    pub relationship_kinds: Vec<WorkspaceSearchRelationshipKind>,
    pub limit: Option<u32>,
    pub node_limit: Option<u32>,
    pub edge_limit: Option<u32>,
}

impl From<WorkspaceSearchParams> for WorkspaceSearchRequest {
    fn from(value: WorkspaceSearchParams) -> Self {
        Self {
            query: value.query,
            from: value
                .from
                .into_iter()
                .map(|selector| WorkspaceSelector {
                    kind: match selector.kind {
                        WorkspaceSearchSelectorKind::File => WorkspaceSelectorKind::File,
                        WorkspaceSearchSelectorKind::Directory => WorkspaceSelectorKind::Directory,
                        WorkspaceSearchSelectorKind::Tag => WorkspaceSelectorKind::Tag,
                        WorkspaceSearchSelectorKind::Mention => WorkspaceSelectorKind::Mention,
                        WorkspaceSearchSelectorKind::Contact => WorkspaceSelectorKind::Contact,
                        WorkspaceSearchSelectorKind::Language => WorkspaceSelectorKind::Language,
                    },
                    value: selector.value,
                })
                .collect(),
            domains: value
                .domains
                .into_iter()
                .map(|domain| match domain {
                    WorkspaceSearchDomainParam::Content => WorkspaceSearchDomain::Content,
                    WorkspaceSearchDomainParam::File => WorkspaceSearchDomain::File,
                    WorkspaceSearchDomainParam::Directory => WorkspaceSearchDomain::Directory,
                    WorkspaceSearchDomainParam::Tag => WorkspaceSearchDomain::Tag,
                    WorkspaceSearchDomainParam::Mention => WorkspaceSearchDomain::Mention,
                    WorkspaceSearchDomainParam::Contact => WorkspaceSearchDomain::Contact,
                    WorkspaceSearchDomainParam::Language => WorkspaceSearchDomain::Language,
                })
                .collect(),
            depth: value.depth,
            direction: match value.direction {
                WorkspaceSearchDirection::Auto => WorkspaceTraversalDirection::Auto,
                WorkspaceSearchDirection::Out => WorkspaceTraversalDirection::Out,
                WorkspaceSearchDirection::In => WorkspaceTraversalDirection::In,
                WorkspaceSearchDirection::Both => WorkspaceTraversalDirection::Both,
            },
            relationship_kinds: value
                .relationship_kinds
                .into_iter()
                .map(|kind| match kind {
                    WorkspaceSearchRelationshipKind::Link => WorkspaceRelationshipKind::Link,
                    WorkspaceSearchRelationshipKind::Tag => WorkspaceRelationshipKind::Tag,
                    WorkspaceSearchRelationshipKind::Mention => WorkspaceRelationshipKind::Mention,
                    WorkspaceSearchRelationshipKind::Language => {
                        WorkspaceRelationshipKind::Language
                    }
                    WorkspaceSearchRelationshipKind::Contains => {
                        WorkspaceRelationshipKind::Contains
                    }
                })
                .collect(),
            limit: value.limit,
            node_limit: value.node_limit,
            edge_limit: value.edge_limit,
        }
    }
}

impl ToolContext {
    /// A context whose tools run to their end.
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self::with_cancel(workspace, Arc::default())
    }

    /// A context whose long tools stop once `cancel` is set: `list_files`
    /// at its next walked entry, `workspace_search` at its next walked entry
    /// or report file and between its graph and search queries, each seed
    /// and each hop of a seed, and `repo_report` at the next walked entry or
    /// counted file of a scan. A stopped tool fails with the workspace's
    /// cancellation error. One graph or search query of a search, with the
    /// pass over the rows it returns, runs without a check, as do the
    /// report's load or snapshot, the write serialization lock wait before a
    /// rescan, and individual filesystem calls and whole reads and writes.
    pub(crate) fn with_cancel(workspace: Arc<Workspace>, cancel: Arc<AtomicBool>) -> Self {
        Self { workspace, cancel }
    }

    fn cancel_flag(&self) -> Option<&AtomicBool> {
        Some(self.cancel.as_ref())
    }
}

/// The built-in tools exposed as named schemas through
/// `standard_tool_schemas()` and `mcp::Server`. An agent calls them over
/// MCP; `tools::execute` dispatches by name through `StandardTool::from_name`.
/// Adding a tool requires a variant here and a handler arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandardTool {
    ReadFile,
    WriteFile,
    ListFiles,
    ResolvePath,
    WorkspaceSearch,
    RepoReport,
}

impl StandardTool {
    pub fn name(self) -> &'static str {
        match self {
            StandardTool::ReadFile => "read_file",
            StandardTool::WriteFile => "write_file",
            StandardTool::ListFiles => "list_files",
            StandardTool::ResolvePath => "resolve_path",
            StandardTool::WorkspaceSearch => "workspace_search",
            StandardTool::RepoReport => "repo_report",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "read_file" => Some(StandardTool::ReadFile),
            "write_file" => Some(StandardTool::WriteFile),
            "list_files" => Some(StandardTool::ListFiles),
            "resolve_path" => Some(StandardTool::ResolvePath),
            "workspace_search" => Some(StandardTool::WorkspaceSearch),
            "repo_report" => Some(StandardTool::RepoReport),
            _ => None,
        }
    }
}

/// Run a tool by name with the given args. Returns the tool's
/// result JSON. Unknown tools error.
pub fn execute(name: &str, args: &Json, ctx: &ToolContext) -> Result<Json> {
    let Some(tool) = StandardTool::from_name(name) else {
        return Err(LlmError::Tool(format!("unknown tool: {name}")));
    };
    match tool {
        StandardTool::ReadFile => exec_read_file(args, ctx),
        StandardTool::ListFiles => exec_list_files(args, ctx),
        StandardTool::ResolvePath => exec_resolve_path(args, ctx),
        StandardTool::WorkspaceSearch => exec_workspace_search(args, ctx),
        StandardTool::RepoReport => exec_repo_report(args, ctx),
        StandardTool::WriteFile => exec_write_file(args, ctx),
    }
}

fn arg_string<'a>(args: &'a Json, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| LlmError::Tool(format!("missing string arg `{key}`")))
}

fn exec_read_file(args: &Json, ctx: &ToolContext) -> Result<Json> {
    let path = arg_string(args, "path")?;
    let offset = match args.get("offset") {
        Some(value) => value.as_u64().ok_or_else(|| {
            LlmError::Tool("invalid `offset`: expected a non-negative integer".to_string())
        })?,
        None => 0,
    };
    refuse_expected_base(args)?;
    // The read stops at the cap, cut back to a character boundary, and
    // takes its stat from the open handle (no second-syscall race), so the
    // file's size comes from the stat and `mtime_ns` can be echoed to the
    // model and accepted back on `write_file` for an OCC check.
    let (content, stat) =
        ctx.workspace
            .read_text_with_stat_bounded_from(path, READ_FILE_CAP_BYTES, offset)?;
    answer_json(&ReadFileAnswer::page(
        path.to_owned(),
        offset,
        content,
        stat.size,
        stat.mtime_ns,
        None,
    ))
}

/// Refuse a present, non-null `expected_base`: this facade has no document lineage to compare it against, and ignoring it would drop a precondition the caller relies on.
fn refuse_expected_base(args: &Json) -> Result<()> {
    match args.get("expected_base") {
        None | Some(Json::Null) => Ok(()),
        Some(_) => Err(LlmError::Tool(EXPECTED_BASE_REFUSAL.to_string())),
    }
}

fn answer_json(answer: &impl Serialize) -> Result<Json> {
    serde_json::to_value(answer).map_err(|e| LlmError::Tool(format!("serialize answer: {e}")))
}

fn exec_list_files(args: &Json, ctx: &ToolContext) -> Result<Json> {
    let prefix = args.get("prefix").and_then(|v| v.as_str());
    // Push prefix scoping into chan-workspace so a narrow `prefix` on a
    // 500k-file workspace walks only the relevant subtree instead of the
    // full root. Sidecar drafts have a separate capability and are not
    // part of this workspace walk; an in-root `.Drafts/` is ordinary content.
    let mut entries: Vec<_> = match prefix {
        Some(p) if !p.is_empty() => ctx
            .workspace
            .list_tree_prefix_unified_cancelable(p.trim_end_matches('/'), ctx.cancel_flag())?,
        _ => ctx
            .workspace
            .list_tree_unified_cancelable(ctx.cancel_flag())?,
    };
    let total = entries.len();
    let truncated = total > LIST_FILES_CAP_ENTRIES;
    if truncated {
        entries.truncate(LIST_FILES_CAP_ENTRIES);
    }
    let count = entries.len();
    let entries = serde_json::to_value(&entries)
        .map_err(|e| LlmError::Tool(format!("serialize tree: {e}")))?;
    let mut out = serde_json::json!({
        "entries": entries,
        "count": count,
        "total": total,
    });
    if truncated {
        out["truncated"] = serde_json::Value::Bool(true);
        out["note"] = serde_json::json!(format!(
            "listing capped at {LIST_FILES_CAP_ENTRIES} of {total}; \
             call again with a `prefix` to narrow."
        ));
    }
    Ok(out)
}

fn exec_resolve_path(args: &Json, ctx: &ToolContext) -> Result<Json> {
    let path = arg_string(args, "path")?;
    let physical = ctx.workspace.resolve_physical_path(path)?;
    let meta = std::fs::symlink_metadata(&physical).ok();
    // This tool resolves only user-root paths; sidecar drafts have a
    // different capability. The `virtual` flag stays for wire stability.
    let out = serde_json::json!({
        "path": path,
        "physical_path": physical.to_string_lossy(),
        "virtual": false,
        "exists": meta.is_some(),
        "is_dir": meta.as_ref().is_some_and(|m| m.is_dir()),
    });
    Ok(out)
}

fn exec_workspace_search(args: &Json, ctx: &ToolContext) -> Result<Json> {
    let params: WorkspaceSearchParams = serde_json::from_value(args.clone())
        .map_err(|error| LlmError::Tool(format!("invalid workspace_search args: {error}")))?;
    let result = ctx
        .workspace
        .workspace_search_cancelable(&params.into(), ctx.cancel_flag())?;
    serde_json::to_value(result)
        .map_err(|error| LlmError::Tool(format!("serialize workspace search: {error}")))
}

fn exec_repo_report(args: &Json, ctx: &ToolContext) -> Result<Json> {
    // Resolve scope. `paths` wins over `prefix` (documented in
    // REPO_REPORT_DESC) so a model that bundles both gets the
    // narrower view it presumably wants.
    let paths: Vec<String> = args
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let prefix = args.get("prefix").and_then(|v| v.as_str()).unwrap_or("");

    let mut report = if !paths.is_empty() {
        ctx.workspace
            .report_for_files_cancelable(&paths, ctx.cancel_flag())?
    } else if !prefix.is_empty() {
        ctx.workspace
            .report_for_prefix_cancelable(prefix, ctx.cancel_flag())?
    } else {
        ctx.workspace.report_cancelable(ctx.cancel_flag())?
    };

    let include_files = args
        .get("include_files")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Take the per-file array out of the report so the serializer
    // below never walks it on the include_files=false path. Holding
    // it on the side also avoids the redundant `report.files.clone()`
    // on the truncate branch the previous code had: we own `files`
    // here and sort/truncate it in place.
    let files = std::mem::take(&mut report.files);
    let total_files = files.len();
    let mut value = serde_json::to_value(&report)
        .map_err(|e| LlmError::Tool(format!("serialize report: {e}")))?;
    let obj = value
        .as_object_mut()
        .expect("Report serializes to a JSON object");

    if !include_files {
        // Drop the (now-empty) per-file array entirely; the agent
        // asked for an overview. The other roll-up fields stay.
        obj.remove("files");
        obj.insert("files_omitted".into(), serde_json::json!(true));
    } else if total_files > REPO_REPORT_FILES_CAP {
        let mut sorted = files;
        // Sort by path so the truncation is stable across calls
        // and the model can predict what it'll see next time.
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        sorted.truncate(REPO_REPORT_FILES_CAP);
        obj.insert(
            "files".into(),
            serde_json::to_value(&sorted)
                .map_err(|e| LlmError::Tool(format!("serialize files: {e}")))?,
        );
        obj.insert("truncated".into(), serde_json::json!(true));
        obj.insert("total_files".into(), serde_json::json!(total_files));
    } else {
        // include_files=true and under the cap: re-insert the full
        // list verbatim. The serializer walks the files we already
        // own; no allocation beyond the resulting JSON value.
        obj.insert(
            "files".into(),
            serde_json::to_value(&files)
                .map_err(|e| LlmError::Tool(format!("serialize files: {e}")))?,
        );
    }

    Ok(value)
}

fn exec_write_file(args: &Json, ctx: &ToolContext) -> Result<Json> {
    let path = arg_string(args, "path")?;
    let content = arg_string(args, "content")?;
    refuse_expected_base(args)?;
    // Enforce the flat 2 MiB tool cap before chan-workspace's path checks,
    // parent-directory creation and temporary-file setup, even when an
    // existing file would qualify for a larger workspace write budget.
    check_write_cap(content)?;
    // Optional optimistic-concurrency token. The agent gets
    // mtime_ns back from `read_file`; passing it here makes the
    // write a compare-and-swap against the file's current mtime,
    // which catches the case where the user (or another tool) has
    // edited the file between the agent's read and its write.
    let expected_mtime_ns = args.get("expected_mtime_ns").and_then(|v| v.as_i64());
    if let Some(expected) = expected_mtime_ns {
        ctx.workspace
            .write_text_if_unchanged(path, Some(expected), None, content)?;
    } else {
        // A caller without an expected mtime gets a plain write, which cannot
        // detect an intervening edit. Flows that read first should always
        // round-trip mtime_ns.
        ctx.workspace.write_text(path, content)?;
    }
    answer_json(&WriteFileAnswer {
        path: path.to_owned(),
        bytes_written: content.len() as u64,
        mtime_ns: None,
        applied_base: None,
    })
}

/// JSON-schema descriptor for one tool in `{name, description, parameters}` form.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolSchema {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Json,
}

/// Return JSON-schema descriptors for the built-in tools.
///
/// Tests use these descriptors to check tool presence, parameters and parity with MCP schemas. The MCP server builds its tool surface through `rmcp` attributes.
pub fn standard_tool_schemas() -> Vec<ToolSchema> {
    vec![
        ToolSchema {
            name: "read_file",
            description: crate::prompts::READ_FILE_DESC,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "POSIX rel path in chan's public namespace."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional byte offset at a UTF-8 character boundary."
                    },
                    "expected_base": expected_base_schema(READ_EXPECTED_BASE_DOC)
                },
                "required": ["path"],
            }),
        },
        ToolSchema {
            name: "write_file",
            description: crate::prompts::WRITE_FILE_DESC,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "expected_mtime_ns": {
                        "type": "integer",
                        "description": "Optional. If set, the write only succeeds when the file's current mtime equals this value (the `mtime_ns` from your prior read_file response). Use this to detect concurrent edits; on conflict the call returns an error and you can re-read."
                    },
                    "expected_base": expected_base_schema(WRITE_EXPECTED_BASE_DOC)
                },
                "required": ["path", "content"],
            }),
        },
        ToolSchema {
            name: "list_files",
            description: crate::prompts::LIST_FILES_DESC,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prefix": {
                        "type": "string",
                        "description": "Optional POSIX rel-path prefix to scope the listing. Empty / omitted lists the whole workspace (capped)."
                    }
                }
            }),
        },
        ToolSchema {
            name: "resolve_path",
            description: crate::prompts::RESOLVE_PATH_DESC,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "POSIX rel path in chan's public namespace."
                    }
                },
                "required": ["path"],
            }),
        },
        ToolSchema {
            name: "workspace_search",
            description: crate::prompts::WORKSPACE_SEARCH_DESC,
            parameters: workspace_search_schema(),
        },
        ToolSchema {
            name: "repo_report",
            description: crate::prompts::REPO_REPORT_DESC,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prefix": {
                        "type": "string",
                        "description": "Optional POSIX rel-path to scope the snapshot to a subdirectory."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional explicit list of POSIX rel-paths. When non-empty, takes precedence over `prefix`."
                    },
                    "include_files": {
                        "type": "boolean",
                        "description": "Include per-file rows in the response (capped at 200). Default false: only totals, per-language roll-ups, and the COCOMO summary are returned."
                    }
                }
            }),
        },
    ]
}

fn workspace_search_schema() -> Json {
    let generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
    serde_json::to_value(generator.into_root_schema_for::<WorkspaceSearchParams>())
        .expect("WorkspaceSearchParams schema serializes")
}

/// Schema of an `expected_base` argument, generated from `Option<HostedBase>` with every subschema inlined: a standard tool schema is one parameters object, with no `$defs` for a `$ref` to point into.
fn expected_base_schema(description: &str) -> Json {
    let mut settings = schemars::generate::SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let mut schema = settings
        .into_generator()
        .subschema_for::<Option<HostedBase>>();
    schema.insert("description".to_owned(), description.into());
    schema.to_value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chan_workspace::Library;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, TempDir, ToolContext) {
        let cfg = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();
        let lib = Library::open_at(cfg.path().join("config.toml")).unwrap();
        lib.register_workspace(workspace_dir.path()).unwrap();
        let workspace = lib.open_workspace(workspace_dir.path()).unwrap();
        let ctx = ToolContext::new(workspace);
        (cfg, workspace_dir, ctx)
    }

    #[test]
    fn read_file_returns_content() {
        let (_cfg, root, ctx) = fixture();
        std::fs::write(root.path().join("a.md"), "hello").unwrap();
        let v = execute("read_file", &serde_json::json!({"path": "a.md"}), &ctx).unwrap();
        assert_eq!(v["content"], "hello");
    }

    #[test]
    fn read_file_offset_answers_the_next_page() {
        let (_cfg, root, ctx) = fixture();
        let text = format!("{}tail", "x".repeat(READ_FILE_CAP_BYTES));
        std::fs::write(root.path().join("paged.md"), &text).unwrap();
        let first = execute("read_file", &serde_json::json!({"path": "paged.md"}), &ctx).unwrap();
        assert_eq!(
            first["content"].as_str().unwrap().len(),
            READ_FILE_CAP_BYTES
        );
        let second = execute(
            "read_file",
            &serde_json::json!({"path": "paged.md", "offset": READ_FILE_CAP_BYTES}),
            &ctx,
        )
        .unwrap();
        assert_eq!(second["content"].as_str().map(str::len), Some(4));
        assert_eq!(second["content"], "tail");
    }

    #[test]
    fn read_file_pages_preserve_multibyte_text() {
        let (_cfg, root, ctx) = fixture();
        let text = format!(
            "{}\u{e9}{}\u{20ac}{}\u{10348}tail",
            "x".repeat(READ_FILE_CAP_BYTES - 1),
            "y".repeat(READ_FILE_CAP_BYTES - 6),
            "z".repeat(READ_FILE_CAP_BYTES - 7),
        );
        std::fs::write(root.path().join("paged.md"), &text).unwrap();
        let mut offset = 0_u64;
        let mut joined = String::new();
        let mut pages = 0;
        loop {
            let args = if offset == 0 {
                serde_json::json!({"path": "paged.md"})
            } else {
                serde_json::json!({"path": "paged.md", "offset": offset})
            };
            let page = execute("read_file", &args, &ctx).unwrap();
            let content = page["content"].as_str().unwrap();
            assert!(!content.is_empty(), "page {pages} made no progress");
            assert!(content.len() <= READ_FILE_CAP_BYTES);
            assert_eq!(page["size"], text.len() as u64);
            joined.push_str(content);
            pages += 1;
            if let Some(next) = page.get("next_offset") {
                assert_eq!(next.as_u64(), Some(offset + content.len() as u64));
                assert_eq!(page["truncated"], true);
                offset = next.as_u64().unwrap();
            } else {
                assert!(page.get("truncated").is_none());
                break;
            }
            assert!(pages < 8, "read_file did not reach the end");
        }
        assert_eq!(joined, text);
        assert_eq!(pages, 4);
    }

    #[test]
    fn read_file_offset_reports_shrink_and_refuses_invalid_offsets() {
        let (_cfg, root, ctx) = fixture();
        let path = root.path().join("paged.md");
        std::fs::write(&path, format!("{}tail", "x".repeat(READ_FILE_CAP_BYTES))).unwrap();
        let first = execute("read_file", &serde_json::json!({"path": "paged.md"}), &ctx).unwrap();
        let offset = first["next_offset"].as_u64().unwrap();
        std::fs::write(&path, "short").unwrap();
        let last = execute(
            "read_file",
            &serde_json::json!({"path": "paged.md", "offset": offset}),
            &ctx,
        )
        .unwrap();
        assert_eq!(last["content"], "");
        assert_eq!(last["size"], 5);
        assert!(last.get("next_offset").is_none());
        assert_ne!(first["size"], last["size"]);

        std::fs::write(&path, "a\u{20ac}b").unwrap();
        let inside = execute(
            "read_file",
            &serde_json::json!({"path": "paged.md", "offset": 2}),
            &ctx,
        )
        .unwrap_err()
        .to_string();
        assert!(inside.contains("offset 2"), "{inside}");
        assert!(inside.contains("byte 1"), "{inside}");
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("2"),
            serde_json::Value::Null,
        ] {
            let error = execute(
                "read_file",
                &serde_json::json!({"path": "paged.md", "offset": invalid}),
                &ctx,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("offset"), "{error}");
        }
    }

    #[test]
    fn read_file_schema_accepts_a_byte_offset() {
        let schema = standard_tool_schemas()
            .into_iter()
            .find(|schema| schema.name == "read_file")
            .unwrap();
        assert!(schema.parameters["properties"]["offset"].is_object());
        assert_eq!(schema.parameters["properties"]["offset"]["minimum"], 0);
    }

    #[test]
    fn write_file_applies_immediately() {
        let (_cfg, _root, ctx) = fixture();
        let v = execute(
            "write_file",
            &serde_json::json!({"path": "a.md", "content": "hello"}),
            &ctx,
        )
        .unwrap();
        assert_eq!(v["path"], "a.md");
        assert_eq!(v["bytes_written"], 5);
        assert_eq!(ctx.workspace.read_text("a.md").unwrap(), "hello");
    }

    #[test]
    fn write_file_accepts_content_at_the_cap() {
        let (_cfg, _root, ctx) = fixture();
        let content = "x".repeat(WRITE_FILE_CONTENT_CAP_BYTES);
        let result = execute(
            "write_file",
            &serde_json::json!({"path": "at-cap.txt", "content": content}),
            &ctx,
        )
        .unwrap();
        assert_eq!(result["bytes_written"], WRITE_FILE_CONTENT_CAP_BYTES);
        assert_eq!(ctx.workspace.read_text("at-cap.txt").unwrap(), content);
    }

    #[test]
    fn write_file_rejects_content_over_the_cap_before_creating_parents() {
        let (_cfg, root, ctx) = fixture();
        let content = "x".repeat(WRITE_FILE_CONTENT_CAP_BYTES + 1);
        let error = execute(
            "write_file",
            &serde_json::json!({"path": "new/nested/file.txt", "content": content}),
            &ctx,
        )
        .unwrap_err();
        assert!(matches!(error, LlmError::Tool(_)), "{error:?}");
        assert!(!root.path().join("new").exists());
    }

    #[test]
    fn write_file_rejects_content_over_the_cap_for_a_larger_existing_file() {
        let (_cfg, root, ctx) = fixture();
        let original = "x".repeat(WRITE_FILE_CONTENT_CAP_BYTES + 2);
        std::fs::write(root.path().join("large.txt"), &original).unwrap();
        let content = "y".repeat(WRITE_FILE_CONTENT_CAP_BYTES + 1);
        assert!(
            content.len() as u64
                <= chan_workspace::semantic_write_budget(Some(original.len() as u64))
        );
        let error = execute(
            "write_file",
            &serde_json::json!({"path": "large.txt", "content": content}),
            &ctx,
        )
        .unwrap_err();
        assert!(matches!(error, LlmError::Tool(_)), "{error:?}");
        assert_eq!(ctx.workspace.read_text("large.txt").unwrap(), original);
    }

    #[test]
    fn unknown_tool_errors() {
        let (_cfg, _root, ctx) = fixture();
        let err = execute("rm_rf", &serde_json::json!({}), &ctx).unwrap_err();
        assert!(matches!(err, LlmError::Tool(_)));
    }

    #[test]
    fn read_file_truncates_large_content() {
        let (_cfg, root, ctx) = fixture();
        let big = "x".repeat(READ_FILE_CAP_BYTES + 1024);
        std::fs::write(root.path().join("big.md"), &big).unwrap();
        let v = execute("read_file", &serde_json::json!({"path": "big.md"}), &ctx).unwrap();
        assert_eq!(v["truncated"], serde_json::Value::Bool(true));
        assert_eq!(
            v["size"].as_u64().unwrap(),
            (READ_FILE_CAP_BYTES + 1024) as u64
        );
        let content = v["content"].as_str().unwrap();
        assert!(content.len() <= READ_FILE_CAP_BYTES);
    }

    /// A file over the cap is answered with its text up to the cap: the
    /// tool reads no further, so bytes past the cap that are not UTF-8 are
    /// neither read nor validated.
    #[test]
    fn read_file_answers_a_file_whose_bytes_past_the_cap_are_not_utf8() {
        let (_cfg, root, ctx) = fixture();
        let mut bytes = "x".repeat(READ_FILE_CAP_BYTES).into_bytes();
        bytes.extend_from_slice(&[0xff; 1024]);
        std::fs::write(root.path().join("big.md"), &bytes).unwrap();
        let v = execute("read_file", &serde_json::json!({"path": "big.md"}), &ctx)
            .expect("the tool refuses a file whose bytes past its cap are not UTF-8");
        assert_eq!(
            v["content"].as_str().map(str::len),
            Some(READ_FILE_CAP_BYTES)
        );
        assert_eq!(v["truncated"], true);
        assert_eq!(v["size"].as_u64(), Some(bytes.len() as u64));
        assert_eq!(
            v["note"],
            format!(
                "file truncated to {READ_FILE_CAP_BYTES} bytes; full size {}",
                bytes.len()
            )
        );
    }

    /// A character that straddles the cap is cut at its first byte, so the
    /// text answered is valid UTF-8 and one byte short of the cap here.
    #[test]
    fn read_file_cuts_a_character_straddling_the_cap_at_its_first_byte() {
        let (_cfg, root, ctx) = fixture();
        let text = format!(
            "{}\u{e9}{}",
            "x".repeat(READ_FILE_CAP_BYTES - 1),
            "y".repeat(16)
        );
        std::fs::write(root.path().join("big.md"), &text).unwrap();
        let v = execute("read_file", &serde_json::json!({"path": "big.md"}), &ctx).unwrap();
        assert_eq!(v["content"], text[..READ_FILE_CAP_BYTES - 1]);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["size"].as_u64(), Some(text.len() as u64));
    }

    #[test]
    fn list_files_filters_by_prefix_and_caps() {
        let (_cfg, root, ctx) = fixture();
        std::fs::create_dir_all(root.path().join("notes")).unwrap();
        std::fs::create_dir_all(root.path().join("recipes")).unwrap();
        std::fs::write(root.path().join("notes/a.md"), "x").unwrap();
        std::fs::write(root.path().join("notes/b.md"), "x").unwrap();
        std::fs::write(root.path().join("recipes/r.md"), "x").unwrap();
        let v = execute("list_files", &serde_json::json!({"prefix": "notes"}), &ctx).unwrap();
        let entries = v["entries"].as_array().unwrap();
        let paths: Vec<&str> = entries
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"notes/a.md"));
        assert!(paths.contains(&"notes/b.md"));
        assert!(!paths.iter().any(|p| p.starts_with("recipes/")));
    }

    /// On Unix `\` is an ordinary character of a name; the listing names the
    /// file as it is, never as the `a/b.md` that names a different path.
    #[cfg(unix)]
    #[test]
    fn list_files_names_a_backslash_name_as_itself() {
        let (_cfg, root, ctx) = fixture();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("a\\b.md"), "x").unwrap();
        std::fs::write(root.path().join("dir/a\\b.md"), "x").unwrap();
        for (args, expected) in [
            (serde_json::json!({}), &["a\\b.md", "dir/a\\b.md"][..]),
            (serde_json::json!({ "prefix": "dir" }), &["dir/a\\b.md"][..]),
        ] {
            let v = execute("list_files", &args, &ctx).unwrap();
            let mut files: Vec<&str> = v["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| entry["is_dir"] != true)
                .map(|entry| entry["path"].as_str().unwrap())
                .collect();
            files.sort();
            assert_eq!(files, expected, "{args}");
        }
    }

    #[test]
    fn list_files_excludes_sidecar_drafts_and_keeps_user_files() {
        let (_cfg, root, ctx) = fixture();
        ctx.workspace.create_draft_dir("untitled-1").unwrap();
        let id = ctx.workspace.draft_id("untitled-1").unwrap();
        ctx.workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled-1/draft.md", &id, "# private draft\n")
            .unwrap();
        assert!(ctx
            .workspace
            .drafts_dir()
            .join("untitled-1/draft.md")
            .exists());
        assert!(!root.path().join("Drafts/untitled-1/draft.md").exists());

        ctx.workspace.create_dir("Drafts").unwrap();
        ctx.workspace
            .write_text("Drafts/visible.md", "# user file\n")
            .unwrap();

        let v = execute("list_files", &serde_json::json!({}), &ctx).unwrap();
        let paths: Vec<&str> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"Drafts"));
        assert!(paths.contains(&"Drafts/visible.md"));
        assert!(!paths.iter().any(|path| path.contains("untitled-1")));

        let v = execute(
            "list_files",
            &serde_json::json!({ "prefix": "Drafts" }),
            &ctx,
        )
        .unwrap();
        let paths: Vec<&str> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"Drafts/visible.md"));
        assert!(!paths.iter().any(|path| path.contains("untitled-1")));
    }

    #[test]
    fn resolve_path_uses_user_root_for_a_sidecar_only_name() {
        let (_cfg, root, ctx) = fixture();
        ctx.workspace.create_draft_dir("untitled-1").unwrap();
        let id = ctx.workspace.draft_id("untitled-1").unwrap();
        ctx.workspace
            .draft_files()
            .unwrap()
            .create_text_new("untitled-1/draft.md", &id, "# private draft\n")
            .unwrap();
        let draft_dir_rel = "Drafts/untitled-1";

        let draft = execute(
            "resolve_path",
            &serde_json::json!({ "path": draft_dir_rel }),
            &ctx,
        )
        .unwrap();
        assert_eq!(draft["path"], draft_dir_rel);
        assert_eq!(draft["virtual"], false);
        assert_eq!(draft["exists"], false);
        assert_eq!(draft["is_dir"], false);
        assert_eq!(
            draft["physical_path"].as_str().unwrap(),
            root.path()
                .canonicalize()
                .unwrap()
                .join(draft_dir_rel)
                .to_string_lossy()
                .into_owned()
        );
        assert_ne!(
            draft["physical_path"].as_str().unwrap(),
            ctx.workspace
                .drafts_dir()
                .join("untitled-1")
                .to_string_lossy()
        );

        let workspace_path =
            execute("resolve_path", &serde_json::json!({"path": "notes"}), &ctx).unwrap();
        assert_eq!(workspace_path["virtual"], false);
        assert_eq!(
            workspace_path["physical_path"].as_str().unwrap(),
            root.path()
                .canonicalize()
                .unwrap()
                .join("notes")
                .to_string_lossy()
                .into_owned()
        );
    }

    #[test]
    fn file_tools_do_not_read_or_write_sidecar_draft_content() {
        let (_cfg, root, ctx) = fixture();
        ctx.workspace.create_draft_dir("untitled-1").unwrap();
        let id = ctx.workspace.draft_id("untitled-1").unwrap();
        let sidecar_rel = "untitled-1/draft.md";
        let workspace_rel = "Drafts/untitled-1/draft.md";
        ctx.workspace
            .draft_files()
            .unwrap()
            .create_text_new(sidecar_rel, &id, "# private draft\n")
            .unwrap();

        assert!(execute(
            "read_file",
            &serde_json::json!({ "path": sidecar_rel }),
            &ctx
        )
        .is_err());
        assert!(execute(
            "read_file",
            &serde_json::json!({ "path": workspace_rel }),
            &ctx
        )
        .is_err());
        execute(
            "write_file",
            &serde_json::json!({ "path": workspace_rel, "content": "# user file\n" }),
            &ctx,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join(workspace_rel)).unwrap(),
            "# user file\n"
        );
        assert_eq!(
            execute(
                "read_file",
                &serde_json::json!({ "path": workspace_rel }),
                &ctx
            )
            .unwrap()["content"],
            "# user file\n"
        );
        assert_eq!(
            ctx.workspace
                .draft_files()
                .unwrap()
                .read(sidecar_rel, &id)
                .unwrap(),
            b"# private draft\n"
        );
    }

    #[test]
    fn workspace_search_uses_typed_selectors_and_core_limits() {
        let (_cfg, _root, ctx) = fixture();
        let result = execute(
            "workspace_search",
            &serde_json::json!({
                "from": [{"kind": "tag", "value": "design"}],
                "domains": ["tag", "file"],
                "depth": 1,
                "direction": "both",
                "relationship_kinds": ["tag"],
                "limit": 1_000_000,
            }),
            &ctx,
        )
        .unwrap();
        assert!(result["workspace"]["root"].is_string());
        assert_eq!(result["traversal"]["direction"], "both");
    }

    #[test]
    fn read_file_returns_mtime_ns_for_round_trip() {
        let (_cfg, root, ctx) = fixture();
        std::fs::write(root.path().join("a.md"), "hello").unwrap();
        let v = execute("read_file", &serde_json::json!({"path": "a.md"}), &ctx).unwrap();
        assert!(
            v["mtime_ns"].is_i64() || v["mtime_ns"].is_null(),
            "mtime_ns should be present (i64) or absent on FSes without ns mtime"
        );
    }

    #[test]
    fn write_file_with_mismatched_mtime_returns_conflict() {
        let (_cfg, _root, ctx) = fixture();
        ctx.workspace.write_text("a.md", "v1").unwrap();
        // Stale mtime from a parallel-universe earlier write.
        let stale = serde_json::json!({
            "path": "a.md",
            "content": "v2",
            "expected_mtime_ns": 1i64,
        });
        let err = execute("write_file", &stale, &ctx).unwrap_err();
        // Typed passthrough: hosts can branch on the kind without
        // string-matching.
        assert!(matches!(err, LlmError::WriteConflict { .. }));
        assert_eq!(ctx.workspace.read_text("a.md").unwrap(), "v1");
    }

    #[test]
    fn write_file_with_matching_mtime_succeeds() {
        let (_cfg, _root, ctx) = fixture();
        ctx.workspace.write_text("a.md", "v1").unwrap();
        let stat = ctx.workspace.stat("a.md").unwrap();
        let args = serde_json::json!({
            "path": "a.md",
            "content": "v2",
            "expected_mtime_ns": stat.mtime_ns,
        });
        let v = execute("write_file", &args, &ctx).unwrap();
        assert_eq!(v["bytes_written"], 2);
        assert_eq!(ctx.workspace.read_text("a.md").unwrap(), "v2");
    }

    #[test]
    fn repo_report_default_omits_files() {
        let (_cfg, root, ctx) = fixture();
        std::fs::write(root.path().join("a.md"), "# a\n").unwrap();
        std::fs::write(root.path().join("b.md"), "# b\n").unwrap();

        let v = execute("repo_report", &serde_json::json!({}), &ctx).unwrap();
        assert_eq!(v["files_omitted"], serde_json::json!(true));
        assert!(v.get("files").is_none());
        assert!(v["totals"]["files"].as_u64().unwrap() >= 2);
        assert!(v["by_language"].is_array());
        assert!(v["cocomo"]["model"].is_string());
    }

    #[test]
    fn repo_report_include_files_returns_rows() {
        let (_cfg, root, ctx) = fixture();
        std::fs::write(root.path().join("a.md"), "# a\n").unwrap();

        let v = execute(
            "repo_report",
            &serde_json::json!({"include_files": true}),
            &ctx,
        )
        .unwrap();
        let files = v["files"].as_array().expect("files present");
        assert!(files.iter().any(|f| f["path"] == "a.md"));
    }

    #[test]
    fn repo_report_prefix_scopes_subdir() {
        let (_cfg, root, ctx) = fixture();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/lib.rs"), "fn x() {}\n").unwrap();
        std::fs::write(root.path().join("README.md"), "# r\n").unwrap();

        let v = execute(
            "repo_report",
            &serde_json::json!({"prefix": "src", "include_files": true}),
            &ctx,
        )
        .unwrap();
        let files = v["files"].as_array().unwrap();
        assert!(files
            .iter()
            .all(|f| f["path"].as_str().unwrap().starts_with("src/")));
    }

    #[test]
    fn repo_report_paths_wins_over_prefix() {
        let (_cfg, root, ctx) = fixture();
        std::fs::write(root.path().join("a.md"), "# a\n").unwrap();
        std::fs::write(root.path().join("b.md"), "# b\n").unwrap();
        std::fs::create_dir_all(root.path().join("docs")).unwrap();
        std::fs::write(root.path().join("docs/x.md"), "# x\n").unwrap();

        let v = execute(
            "repo_report",
            &serde_json::json!({
                "prefix": "docs",
                "paths": ["a.md"],
                "include_files": true,
            }),
            &ctx,
        )
        .unwrap();
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["path"], "a.md");
    }

    #[test]
    fn repo_report_appears_in_standard_schemas() {
        let schemas = standard_tool_schemas();
        assert!(schemas.iter().any(|s| s.name == "repo_report"));
        assert!(schemas.iter().any(|s| s.name == "resolve_path"));
        assert!(schemas.iter().any(|s| s.name == "workspace_search"));
        assert!(!schemas.iter().any(|s| s.name == "search_content"));
        assert!(!schemas.iter().any(|s| s.name.starts_with("graph_")));
    }

    #[test]
    fn write_file_rejects_non_text_via_chan_workspace() {
        let (_cfg, _root, ctx) = fixture();
        let err = execute(
            "write_file",
            &serde_json::json!({"path": "img.png", "content": "x"}),
            &ctx,
        )
        .unwrap_err();
        // chan-workspace's editable-text gate fires; the agent cannot
        // bypass it through the tool sandbox. Typed PathRefused so
        // hosts can render a specific "wrong extension" message.
        assert!(matches!(err, LlmError::PathRefused(_)));
    }

    /// `text_page` answers an offset as the bounded disk read answers it for
    /// the same bytes: the same page, or for an offset inside a character the
    /// same error naming the character's first byte. Any offset at or past
    /// the end, however large, is an empty page.
    #[test]
    fn text_page_refuses_an_offset_inside_a_character_like_the_disk_read() {
        const TEXT: &str = "a\u{20ac}b";
        let (_cfg, root, ctx) = fixture();
        for text in [TEXT, "a\u{10348}b", "\u{e9}\u{e9}"] {
            std::fs::write(root.path().join("chars.md"), text).unwrap();
            for offset in 0..=text.len() as u64 + 1 {
                let disk = execute(
                    "read_file",
                    &serde_json::json!({"path": "chars.md", "offset": offset}),
                    &ctx,
                )
                .map(|page| page["content"].clone())
                .map_err(|error| error.to_string());
                let hosted = text_page(text, offset)
                    .map(Json::from)
                    .map_err(|error| error.to_string());
                assert_eq!(hosted, disk, "{text:?} at byte {offset}");
            }
        }
        let inside = text_page(TEXT, 2).unwrap_err().to_string();
        assert!(
            inside.ends_with("offset 2 falls inside a UTF-8 character starting at byte 1"),
            "{inside}"
        );
        let len = TEXT.len() as u64;
        assert_eq!(text_page(TEXT, len).unwrap(), "");
        assert_eq!(text_page(TEXT, len + 1).unwrap(), "");
        // Checks taken in the wrong order could walk down from the largest
        // offset without end, so it runs where a hang becomes a failure.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(
                text_page(TEXT, u64::MAX)
                    .map(str::to_owned)
                    .map_err(|error| error.to_string()),
            );
        });
        assert_eq!(
            receiver.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(Ok(String::new()))
        );
    }

    /// The wire form of `base`, written field by field so a decoding check
    /// does not lean on the serializer.
    fn base_json(base: &HostedBase) -> Json {
        serde_json::json!({
            "path": base.path,
            "epoch": base.epoch,
            "version": base.version,
            "checkpoint": base.checkpoint.as_ref().map(|checkpoint| serde_json::json!({
                "version": checkpoint.version,
                "mtime_ns": checkpoint.mtime_ns,
                "size": checkpoint.size,
                "sha256": checkpoint.sha256,
            })),
        })
    }

    /// A base that passes every rule, with each bound clear of its limit.
    fn valid_base() -> HostedBase {
        HostedBase {
            path: "dir/notes.md".to_owned(),
            epoch: "0123456789abcdef0123456789abcdef".to_owned(),
            version: 7,
            checkpoint: Some(HostedCheckpoint {
                version: Some(7),
                mtime_ns: Some("1700000000123456789".to_owned()),
                size: 42,
                sha256: "0123456789abcdef".repeat(4),
            }),
        }
    }

    fn decoded_base(base: &HostedBase) -> std::result::Result<HostedBase, String> {
        serde_json::from_value::<HostedBase>(base_json(base)).map_err(|error| error.to_string())
    }

    fn with_checkpoint(edit: impl FnOnce(&mut HostedCheckpoint)) -> HostedBase {
        let mut base = valid_base();
        edit(base.checkpoint.as_mut().unwrap());
        base
    }

    /// Each field refuses every spelling a document lineage never mints, one
    /// field at a time, through `check` and through decoding, which names the
    /// same field. A path keeps one meaning on every host.
    #[test]
    fn hosted_base_check_refuses_each_bad_field() {
        let valid = valid_base();
        assert_eq!(valid.check(), Ok(()));
        assert_eq!(decoded_base(&valid), Ok(valid.clone()));

        let epoch = valid.epoch.clone();
        let sha256 = "0123456789abcdef".repeat(4);
        let mut refused: Vec<(HostedBase, &str)> = [
            "", "/a", "\\a", "C:a", "c:/a", "a/../b", "a\\..\\b", "./a", "a/./b", "a//b", "a/",
            "a\0b", "\\\\?\\a",
        ]
        .into_iter()
        .map(|path| {
            let base = HostedBase {
                path: path.to_owned(),
                ..valid_base()
            };
            (base, "path")
        })
        .collect();
        for bad in [
            epoch[..31].to_owned(),
            format!("{epoch}0"),
            epoch.to_uppercase(),
            epoch.replacen('f', "g", 1),
        ] {
            let base = HostedBase {
                epoch: bad,
                ..valid_base()
            };
            refused.push((base, "epoch"));
        }
        let base = HostedBase {
            version: MAX_SAFE + 1,
            ..valid_base()
        };
        refused.push((base, "version"));
        refused.push((
            with_checkpoint(|checkpoint| checkpoint.version = Some(8)),
            "checkpoint.version",
        ));
        for bad in ["-1", "01", "+1", "1.0", " 1", "9223372036854775808"] {
            refused.push((
                with_checkpoint(|checkpoint| checkpoint.mtime_ns = Some(bad.to_owned())),
                "checkpoint.mtime_ns",
            ));
        }
        refused.push((
            with_checkpoint(|checkpoint| checkpoint.size = MAX_SAFE + 1),
            "checkpoint.size",
        ));
        for bad in [
            sha256[..63].to_owned(),
            format!("{sha256}0"),
            sha256.to_uppercase(),
        ] {
            refused.push((
                with_checkpoint(|checkpoint| checkpoint.sha256 = bad),
                "checkpoint.sha256",
            ));
        }
        for (base, field) in &refused {
            assert_eq!(base.check(), Err(*field), "{base:?}");
            assert_eq!(
                decoded_base(base),
                Err(format!("expected_base: invalid {field}")),
                "{base:?}"
            );
        }

        let accepted = [
            HostedBase {
                path: "a".to_owned(),
                ..valid_base()
            },
            HostedBase {
                path: "dir/sub/notes.md".to_owned(),
                ..valid_base()
            },
            HostedBase {
                version: MAX_SAFE,
                ..valid_base()
            },
            HostedBase {
                checkpoint: None,
                ..valid_base()
            },
            with_checkpoint(|checkpoint| checkpoint.version = None),
            with_checkpoint(|checkpoint| checkpoint.mtime_ns = None),
            with_checkpoint(|checkpoint| checkpoint.mtime_ns = Some("0".to_owned())),
            with_checkpoint(|checkpoint| checkpoint.mtime_ns = Some(i64::MAX.to_string())),
            with_checkpoint(|checkpoint| checkpoint.size = MAX_SAFE),
        ];
        for base in &accepted {
            assert_eq!(base.check(), Ok(()), "{base:?}");
            assert_eq!(decoded_base(base), Ok(base.clone()), "{base:?}");
        }

        // On Unix a backslash inside a name is a literal character of that
        // name; on Windows it separates components, which a base never
        // spells.
        let backslashed = HostedBase {
            path: "dir/a\\b.md".to_owned(),
            ..valid_base()
        };
        #[cfg(windows)]
        {
            assert_eq!(backslashed.check(), Err("path"));
            assert_eq!(
                decoded_base(&backslashed),
                Err("expected_base: invalid path".to_owned())
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(backslashed.check(), Ok(()));
            assert_eq!(decoded_base(&backslashed), Ok(backslashed.clone()));
        }
    }
}

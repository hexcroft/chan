// Filesystem helpers for the workspace:
//   - atomic_write: tmpfile + fsync + rename. Used everywhere that
//     touches a file on behalf of the user. We never want a half-
//     written note.
//   - resolve_safe / resolve_safe_strict: normalize a request path
//     and reject anything that escapes the workspace root via `..` or
//     a symlink pointing outside.
//   - ensure_regular_file: lstat-based gate that rejects symlinks,
//     FIFOs, sockets, char/block devices, and directories before
//     we open a path for read or write. Without it, opening a FIFO
//     blocks waiting for a writer; opening /dev/zero never returns;
//     opening through a symlink can escape the workspace sandbox.
//   - is_editable_text: extension whitelist gate.
//   - walk_workspace / list_tree: recursive listing scoped to the workspace,
//     skipping `.git/`, `.chan/` and atomic-write temporaries at any
//     depth and dropping non-regular non-dir entries (symlinks, devices,
//     sockets) so the UI tree and the indexer never see them.
//
// Symlink policy: we never traverse a symlink that points outside
// the workspace's canonical root. Symlinks that resolve back inside
// the workspace are also rejected by default for the read/write API
// (final-component check via lstat) so a user's intentional
// `today.md -> 2026-05-06.md` doesn't silently get clobbered by
// atomic_write, and so reads always see real files. A future
// follower-mode could relax this once we've thought through the
// editor UX.

use std::collections::HashMap;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use ignore::gitignore::Gitignore;
use ignore::Match;
use serde::{Deserialize, Serialize};
use walkdir::{DirEntry, WalkDir};

pub use chan_report::rel_path_text;

use crate::error::{ChanError, Result};
use crate::file_identity::{FileId, FileJudgment, FileNumber, FilePin, WrittenFile};
use crate::vcs::is_vcs_control_path;
use crate::workspace::{FileStat, WorkspaceGeneration};

#[path = "atomic_write_temp.rs"]
mod atomic_write_temp;
#[cfg(unix)]
pub(crate) use atomic_write_temp::claim_hidden;
#[cfg(unix)]
pub(crate) use atomic_write_temp::claim_named;
pub(crate) use atomic_write_temp::is_made_temp_name;
pub(crate) use atomic_write_temp::reserve_name;
pub(crate) use atomic_write_temp::AtomicWriteStage;
pub(crate) use atomic_write_temp::{with_fresh_name, AtomicWriteDestination, AtomicWriteTemp};

/// Semantic policy applied by `Workspace::write_atomic_stream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicWriteKind {
    /// Editable UTF-8 content governed by the semantic text budget.
    Text,
    /// Opaque bytes governed by the binary-write budget.
    Bytes,
}

impl AtomicWriteKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Bytes => "bytes",
        }
    }
}

/// Chunk sink passed to `Workspace::write_atomic_stream`.
///
/// The sink writes directly to a same-directory temporary file. Callers never
/// receive the temporary path and cannot commit it themselves.
pub trait AtomicWriteSink {
    /// Append one chunk, enforcing the semantic budget before it reaches disk.
    fn write_chunk(&mut self, chunk: &[u8]) -> Result<()>;
    /// Bytes accepted so far.
    fn bytes_written(&self) -> u64;
    /// Maximum bytes this write may commit.
    fn limit(&self) -> u64;
}

/// True for paths whose class is editable through the UTF-8 text
/// gate (`Workspace::read_text` / `Workspace::write_text`). This is the
/// **editor**'s gate: every kind of textual file users can round-
/// trip through a UTF-8 buffer (markdown-class .md/.txt plus
/// arbitrary source / config text files like .py, .json, .yaml,
/// Makefile, Dockerfile, ...).
///
/// For the **indexer / graph** gate (markdown-class only, the
/// subset chan parses for headings / links / tokens) use
/// `is_indexable_text` instead. A `.py` file is `is_editable_text`
/// but not `is_indexable_text`.
pub fn is_editable_text(rel: &str) -> bool {
    matches!(classify(rel), FileClass::EditableText | FileClass::Text)
}

/// True for paths whose class is markdown-style content the indexer
/// and graph parse (`.md` / `.txt`, i.e. `FileClass::EditableText`).
/// Drives every per-file ingestion path: tantivy index entries,
/// graph nodes, link / token / heading extraction, link-rewrite on
/// rename, reindex-after-restore, etc.
///
/// Distinct from `is_editable_text`, which widens to any text file
/// the editor can edit. Arbitrary source-class text (`FileClass::Text`)
/// is editable but is **not** indexed: false positives like `#include`
/// looking like a `#tag` would pollute the graph, so this predicate stays
/// narrow.
pub fn is_indexable_text(rel: &str) -> bool {
    matches!(classify(rel), FileClass::EditableText)
}

/// True for files that should be parsed for Markdown-only semantic tokens.
///
/// `.txt` remains indexable text for full-text search, headings, and links, but
/// it is not Markdown for tag extraction. Without this narrower gate a plain
/// text note can create `#tag` graph nodes from incidental prose.
pub fn is_markdown_file(rel: &str) -> bool {
    rel.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"))
}

/// Coarse content class derived from a path's extension and (for
/// well-known no-extension files) basename. Drives:
///   - which files the editor reads/writes through the UTF-8 gate
///     (`read_text` / `write_text`): any `EditableText` or `Text`.
///   - which files the search index + graph ingest: `EditableText`
///     only (markdown-class .md / .txt). See `is_indexable_text`.
///   - which files the editor previews as media (`Image`, `Pdf`).
///   - everything else falls through to `Other`: still walkable,
///     readable as bytes, renameable / removeable. A caller that can read the
///     file may content-sniff it for the editor; the indexer still excludes it.
///
/// Extension matching is ASCII case-insensitive. Files with an
/// extension we don't recognize fall back to a basename check
/// against well-known textual filenames (Makefile, Dockerfile,
/// LICENSE, .gitignore, ...). The classifier does no I/O; callers that can
/// read the file sniff `Other` content with `looks_like_text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileClass {
    /// `.md`, `.txt`. Editable through `read_text` / `write_text`,
    /// indexed by tantivy, parsed for graph edges + headings.
    EditableText,
    /// Source / config text the editor can edit but the indexer
    /// does not parse. Covers programming-language extensions
    /// (.py, .rs, .c, .go, ...), config formats (.toml, .yaml,
    /// .json, .ini, ...), shell scripts, web sources, build files,
    /// and well-known no-extension files (Makefile, Dockerfile,
    /// LICENSE, .gitignore, ...).
    Text,
    /// `.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`, `.svg`, `.avif`, `.bmp`.
    /// Read-only via `read` / `write_bytes`; the editor's inspector
    /// pane previews these inline.
    Image,
    /// `.pdf`. Same I/O contract as `Image`; reserved as a separate
    /// class so the editor renders it through a dedicated viewer
    /// (browser PDF.js / inspector preview) rather than as a generic
    /// download.
    Pdf,
    /// Anything else (archives, audio, video, fonts, files with an
    /// unknown extension and no known basename). Walkable, byte-
    /// readable, renameable. Not indexed, not editable as text.
    Other,
}

/// Filesystem-level classification for a workspace-relative path.
///
/// This is the read/inspector-side twin of the write path's
/// `ensure_regular_file` guard: it uses lstat semantics, never opens
/// the path, and keeps symlinks visible as symlinks instead of
/// resolving them into their targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PathClass {
    pub kind: PathKind,
    pub permission: PathPermission,
    /// `nlink` for regular files on Unix, otherwise 1.
    pub link_count: u64,
    /// Raw `readlink` target for symlinks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<PathBuf>,
    /// True when a symlink target resolves outside the workspace root.
    #[serde(default, skip_serializing_if = "is_false")]
    pub target_escapes_workspace: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    Directory,
    Symlink,
    RegularFile,
    Fifo,
    Socket,
    BlockDevice,
    CharDevice,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathPermission {
    ReadWrite,
    ReadOnly,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Classify a workspace-relative path without opening it. The path may be
/// the empty string, which classifies the workspace root itself.
pub fn classify_path(root: &Path, rel: &str) -> Result<PathClass> {
    let abs = if rel.is_empty() {
        root.to_path_buf()
    } else {
        let joined = resolve_safe(root, rel)?;
        ensure_parent_inside_root(root, &joined)?;
        joined
    };
    classify_abs(root, &abs)
}

/// Classify an already-resolved absolute path under `root`.
pub fn classify_abs(root: &Path, abs: &Path) -> Result<PathClass> {
    let meta = std::fs::symlink_metadata(abs)?;
    let ft = meta.file_type();
    let kind = path_kind(&ft);
    let permission = if meta.permissions().readonly() {
        PathPermission::ReadOnly
    } else {
        PathPermission::ReadWrite
    };
    let target = if ft.is_symlink() {
        std::fs::read_link(abs).ok()
    } else {
        None
    };
    let target_escapes_workspace = target
        .as_deref()
        .is_some_and(|target| symlink_target_escapes_workspace(root, abs, target));
    Ok(PathClass {
        kind,
        permission,
        link_count: if ft.is_file() && !ft.is_symlink() {
            nlink(&meta)
        } else {
            1
        },
        target,
        target_escapes_workspace,
    })
}

fn path_kind(ft: &std::fs::FileType) -> PathKind {
    if ft.is_dir() {
        return PathKind::Directory;
    }
    if ft.is_symlink() {
        return PathKind::Symlink;
    }
    if ft.is_file() {
        return PathKind::RegularFile;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return PathKind::Fifo;
        }
        if ft.is_socket() {
            return PathKind::Socket;
        }
        if ft.is_block_device() {
            return PathKind::BlockDevice;
        }
        if ft.is_char_device() {
            return PathKind::CharDevice;
        }
    }
    PathKind::Other
}

#[cfg(unix)]
fn nlink(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn nlink(_meta: &Metadata) -> u64 {
    1
}

fn ensure_parent_inside_root(root: &Path, abs: &Path) -> Result<()> {
    let Some(parent) = abs.parent() else {
        return Ok(());
    };
    let root_canon = root
        .canonicalize()
        .map_err(|e| ChanError::io_with_context(e, "canonicalize workspace root"))?;
    if parent == root || parent == root_canon {
        return Ok(());
    }
    let parent_canon = parent
        .canonicalize()
        .map_err(|e| ChanError::io_with_context(e, "canonicalize path parent"))?;
    if !parent_canon.starts_with(&root_canon) {
        return Err(ChanError::SymlinkEscape(abs.to_path_buf()));
    }
    Ok(())
}

fn symlink_target_escapes_workspace(root: &Path, link_abs: &Path, target: &Path) -> bool {
    let target_abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_abs.parent().unwrap_or(root).join(target)
    };
    !target_inside_root(root, &target_abs)
}

fn target_inside_root(root: &Path, path: &Path) -> bool {
    let Ok(root_canon) = root.canonicalize() else {
        return false;
    };
    let mut probe = path;
    loop {
        match probe.canonicalize() {
            Ok(canon) => return canon.starts_with(&root_canon),
            // A missing leaf is expected for a dangling symlink target. Walking
            // to its deepest existing ancestor preserves the symlink-aware
            // guarantee. Other failures leave containment unknown and refuse.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match probe.parent() {
                Some(parent) => probe = parent,
                None => return false,
            },
            Err(_) => return false,
        }
    }
}

/// Classify a relative path by extension first, then by basename
/// (for well-known no-extension files). See `FileClass` for the
/// downstream behaviour each class triggers.
pub fn classify(rel: &str) -> FileClass {
    // Extension path: rsplit_once('.') splits "Cargo.toml" into
    // ("Cargo", "toml"); for ".gitignore" it splits into
    // ("", "gitignore"). Both shapes feed `classify_ext` after
    // ASCII-lowercasing.
    if let Some((_, ext)) = rel.rsplit_once('.') {
        if !ext.is_empty() {
            let lower = ext.to_ascii_lowercase();
            if let Some(c) = classify_ext(&lower) {
                return c;
            }
            // Extension is present but not in the known set. Fall
            // through to the basename check so a file like
            // ".gitignore" still resolves via its full name.
        }
    }
    let basename = rel.rsplit('/').next().unwrap_or(rel);
    if let Some(c) = classify_basename(basename) {
        return c;
    }
    FileClass::Other
}

/// Extension -> FileClass for known suffixes. `ext` must already
/// be ASCII-lowercased. Returns `None` for anything not on the
/// whitelist so `classify` can fall back to the basename check.
fn classify_ext(ext: &str) -> Option<FileClass> {
    let class = match ext {
        // Markdown-class: indexed + graph-parsed.
        "md" | "txt" => FileClass::EditableText,

        // Media + dedicated preview classes.
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "avif" | "bmp" => FileClass::Image,
        "pdf" => FileClass::Pdf,

        // Source / config text. Editable, not indexed.
        //
        // The list errs on the side of inclusion for common
        // programming languages and config formats; obscure or
        // ambiguous extensions stay out and either resolve via
        // basename ("Makefile") or fall to `Other` (we'd rather
        // refuse a sketchy ext than risk opening a binary as
        // text). Callers content-sniff unknown files classified as `Other`.
        "rs" | "py" | "pyi" | "pyx" | "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx"
        | "m" | "mm" | "go" | "java" | "kt" | "kts" | "swift" | "js" | "jsx" | "ts" | "tsx"
        | "mjs" | "cjs" | "rb" | "php" | "pl" | "pm" | "lua" | "r" | "scala" | "sc" | "clj"
        | "cljs" | "cljc" | "ml" | "mli" | "hs" | "lhs" | "erl" | "hrl" | "ex" | "exs" | "dart"
        | "nim" | "zig" | "vue" | "svelte" | "astro" | "elm" | "fs" | "fsi" | "fsx" | "tcl"
        | "awk" | "asm" | "vb" | "sh" | "bash" | "zsh" | "fish" | "ksh" | "csh" | "tcsh"
        | "ps1" | "psm1" | "psd1" | "toml" | "yaml" | "yml" | "json" | "json5" | "jsonl"
        | "ndjson" | "ini" | "cfg" | "conf" | "properties" | "env" | "envrc" | "lock" | "html"
        | "htm" | "css" | "scss" | "sass" | "less" | "xml" | "xhtml" | "xsl" | "xslt" | "rss"
        | "atom" | "csv" | "tsv" | "sql" | "log" | "excalidraw" | "mk" | "mak" | "cmake"
        | "bzl" | "ninja" | "gradle" | "patch" | "diff" | "rst" | "adoc" | "asciidoc" | "org"
        | "tex" | "latex" | "ltx" | "bib" | "gitignore" | "gitattributes" | "editorconfig"
        | "npmrc" | "nvmrc" | "babelrc" | "prettierrc" | "eslintrc" | "eslintignore"
        | "dockerignore" | "cs" | "d" | "edn" | "f" | "f90" | "f95" | "gql" | "graphql" | "jl"
        | "jsonc" | "odin" | "proto" | "s" | "sv" | "v" | "verilog" | "vhd" | "vhdl" => {
            FileClass::Text
        }

        _ => return None,
    };
    Some(class)
}

/// Basename -> FileClass for well-known no-extension or all-caps
/// filenames. Used as the fallback when the extension is missing
/// or unknown; returns `None` so `classify` can settle on
/// `Other` when nothing matches.
fn classify_basename(name: &str) -> Option<FileClass> {
    let class = match name {
        "Makefile" | "GNUmakefile" | "BSDmakefile" | "makefile" => FileClass::Text,
        "Dockerfile" | "Containerfile" => FileClass::Text,
        "Rakefile" | "Gemfile" | "Procfile" | "Justfile" | "Vagrantfile" | "Berksfile"
        | "Brewfile" => FileClass::Text,
        "LICENSE" | "LICENCE" | "COPYING" | "COPYRIGHT" | "NOTICE" | "AUTHORS" | "CONTRIBUTORS"
        | "README" | "TODO" | "NEWS" | "CHANGELOG" | "HISTORY" | "INSTALL" | "MANIFEST" => {
            FileClass::Text
        }
        _ => return None,
    };
    Some(class)
}

/// Leading bytes `Workspace::sniff_is_text` reads and hands to
/// `looks_like_text` for every path `is_editable_text` refuses, so the
/// sniff costs one small read. The verdict covers only this prefix: a
/// NUL or an invalid UTF-8 sequence in it refuses the file, but a
/// binary file whose first 8 KiB are NUL-free valid UTF-8 (a long
/// ASCII header) passes, as does a file whose first NUL or invalid
/// byte comes later. The editor's full text reads decode the whole
/// file and fail on invalid UTF-8 anywhere; a later NUL is valid UTF-8
/// and reads as text.
pub const TEXT_SNIFF_BYTES: usize = 8192;

/// Content sniff for files `classify` settles on `FileClass::Other`:
/// treat the sampled bytes as text when they hold no NUL byte and are
/// valid UTF-8. This is the hand-rolled "magic" the editor and file
/// browser use so extensionless or odd-suffix text files (`.zshrc`,
/// `*.service`, `Kconfig`, a stray `Makefile.inc`) open instead of
/// being refused as binary. Deliberately dependency-free: a NUL byte
/// is the canonical binary marker, and UTF-8 validity rejects Latin-1
/// / UTF-16 / arbitrary byte soup without pulling in libmagic / infer.
///
/// `bytes` is a *prefix* of the file (the first `TEXT_SNIFF_BYTES`),
/// so a multibyte UTF-8 character may be cut mid-sequence at the end
/// of the sample. That single trailing truncation is tolerated; any
/// other invalid sequence, or any NUL anywhere in the sample, fails.
pub fn looks_like_text(bytes: &[u8]) -> bool {
    // NUL is the canonical "this is binary" signal. It is itself
    // valid UTF-8 (U+0000), so the from_utf8 check below would pass
    // it; screen for it explicitly first.
    if bytes.contains(&0) {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        // `error_len() == None` is "unexpected end of input": a
        // multibyte char straddling the sample boundary. The bytes
        // before it are valid UTF-8, so the file still reads as text.
        // A `Some(_)` error_len is a genuinely invalid byte sequence.
        Err(e) => e.error_len().is_none(),
    }
}

/// Sniff the raster image type of `bytes` by its leading magic bytes,
/// returning the MIME string, or `None` when the header matches no known
/// format. The `cs copy` path uses this to type stdin that arrives with no
/// filename (the extension classifier in `classify` cannot help there).
///
/// Same hand-rolled, dependency-free spirit as `looks_like_text`: a handful
/// of well-known signatures rather than pulling in `infer` / libmagic. Only
/// the formats the clipboard round-trip cares about are listed; SVG is XML
/// text (handled by `looks_like_text`), not sniffed here.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Caller-supplied list of directory names that the indexing /
/// graph-rebuild walks should not descend into. Matched at any
/// depth by exact basename, case-insensitive. `Library` loads the
/// default noise list (`node_modules`, `target`, `__pycache__`,
/// ...) from the registry config so a user pointing chan at a
/// source tree doesn't burn CPU indexing dependencies.
///
/// What this is NOT:
///   - Glob matching. Basename equality keeps the chan config simple and the walker cheap.
///   - A trash / lock / sandbox gate. `.git` / `.chan` skip is
///     hardcoded in `walk_workspace`; those are invariants, not
///     policy. The filter is purely additive on top.
///   - A read/write/list gate. `Workspace::list_tree` (the editor's
///     file-tree view) stays unfiltered so the user can still
///     open files inside a "noisy" dir on demand. Only the
///     reindex paths consult the filter.
#[derive(Debug, Clone, Default)]
pub struct WalkFilter {
    /// Directory basenames to skip at any depth.
    pub excluded_dir_names: Vec<String>,
}

impl WalkFilter {
    pub fn new<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            excluded_dir_names: names.into_iter().map(Into::into).collect(),
        }
    }

    /// True when `name` is an excluded directory basename.
    pub fn is_excluded(&self, name: &str) -> bool {
        self.excluded_dir_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
    }
}

/// Why a workspace-relative path is outside the generated index scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexScopeExclusion {
    Hard,
    Gitignore,
    Configured,
}

/// Result of applying one immutable workspace scope policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexScopeDecision {
    Include,
    Exclude(IndexScopeExclusion),
    /// Narrow VCS state needed by watcher consumers to detect checkouts.
    VcsControl,
}

/// One directory-local `.gitignore` matcher cached by this policy generation.
#[derive(Clone, Debug)]
struct RepositoryIgnoreLayer {
    matcher: Gitignore,
    whitelist_prefixes: Vec<PathBuf>,
}

/// Repository `.gitignore` rules, discovered lazily along requested paths.
///
/// Loading only ancestor files keeps `Workspace::open` metadata-only: a policy
/// construction never scans the workspace. Each directory-local matcher is
/// cached after its first use, so all consumers of this policy Arc share the
/// same interpretation until a `.gitignore` event replaces the generation.
#[derive(Debug)]
struct RepositoryIgnores {
    root: PathBuf,
    layers: Mutex<HashMap<PathBuf, RepositoryIgnoreLayer>>,
}

#[derive(Debug, Default)]
struct RepositoryIgnoreDecision {
    matched: Option<IndexScopeDecision>,
    may_reinclude_descendant: bool,
}

impl RepositoryIgnores {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            layers: Mutex::new(HashMap::new()),
        }
    }

    fn decision(&self, rel: &str, is_dir: bool) -> RepositoryIgnoreDecision {
        let path = self.root.join(rel);
        let mut result = RepositoryIgnoreDecision::default();
        for dir in self.ancestor_dirs(rel) {
            let layer = self.layer(&dir);
            result.may_reinclude_descendant |= layer
                .whitelist_prefixes
                .iter()
                .any(|prefix| paths_overlap(prefix, &path));
            match layer.matcher.matched_path_or_any_parents(&path, is_dir) {
                Match::None => {}
                Match::Ignore(_) => {
                    result.matched =
                        Some(IndexScopeDecision::Exclude(IndexScopeExclusion::Gitignore));
                }
                Match::Whitelist(_) => {
                    result.matched = Some(IndexScopeDecision::Include);
                }
            }
        }
        if is_dir {
            let layer = self.layer(&path);
            result.may_reinclude_descendant |= layer
                .whitelist_prefixes
                .iter()
                .any(|prefix| paths_overlap(prefix, &path));
        }
        result
    }

    /// `.gitignore` files apply to entries below their directory, never the
    /// directory that contains the file itself.
    fn ancestor_dirs(&self, rel: &str) -> Vec<PathBuf> {
        let mut dirs = vec![self.root.clone()];
        let mut current = self.root.clone();
        let Some(parent) = Path::new(rel).parent() else {
            return dirs;
        };
        for component in parent.components() {
            let Component::Normal(component) = component else {
                continue;
            };
            current.push(component);
            dirs.push(current.clone());
        }
        dirs
    }

    fn layer(&self, dir: &Path) -> RepositoryIgnoreLayer {
        let mut layers = self.layers.lock().unwrap();
        if let Some(layer) = layers.get(dir) {
            return layer.clone();
        }
        let path = dir.join(".gitignore");
        let (matcher, error) = Gitignore::new(&path);
        if let Some(error) = error {
            tracing::warn!(%error, path = %path.display(), "failed to load repository gitignore");
        }
        let layer = RepositoryIgnoreLayer {
            whitelist_prefixes: gitignore_whitelist_prefixes(&path),
            matcher,
        };
        layers.insert(dir.to_path_buf(), layer.clone());
        layer
    }
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Return the fixed path prefix of each negation. Extraction stops at the first
/// component with an unescaped wildcard or unterminated escape. A pattern with
/// no literal prefix applies anywhere below its `.gitignore` directory.
fn gitignore_whitelist_prefixes(path: &Path) -> Vec<PathBuf> {
    let Some(base) = path.parent() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter_map(|line| gitignore_whitelist_prefix(base, line))
        .collect()
}

fn gitignore_whitelist_prefix(base: &Path, line: &str) -> Option<PathBuf> {
    let line = line.trim_end();
    let pattern = line.strip_prefix('!')?;
    if pattern.is_empty() {
        return None;
    }
    let (anchored, pattern) = pattern
        .strip_prefix('/')
        .map_or((false, pattern), |pattern| (true, pattern));
    let pattern = pattern.trim_end_matches('/');
    if !anchored && !pattern.contains('/') {
        return Some(base.to_path_buf());
    }
    let mut prefix = base.to_path_buf();
    for component in pattern.split('/') {
        if component.is_empty() {
            continue;
        }
        let mut literal = String::new();
        let mut escaped = false;
        let mut wildcard = false;
        for ch in component.chars() {
            if escaped {
                literal.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if matches!(ch, '*' | '?' | '[') {
                wildcard = true;
                break;
            } else {
                literal.push(ch);
            }
        }
        if wildcard || escaped || literal.is_empty() {
            break;
        }
        if matches!(literal.as_str(), "." | "..") {
            break;
        }
        prefix.push(literal);
    }
    Some(prefix)
}

/// One generated scope shared by index, graph, report, reconcile, and watch.
#[derive(Debug)]
pub struct IndexScopePolicy {
    root: PathBuf,
    generation: WorkspaceGeneration,
    configured: WalkFilter,
    repository_ignores: RepositoryIgnores,
}

impl IndexScopePolicy {
    pub fn new(
        root: PathBuf,
        generation: WorkspaceGeneration,
        configured: WalkFilter,
    ) -> Result<Self> {
        Ok(Self {
            repository_ignores: RepositoryIgnores::new(root.clone()),
            root,
            generation,
            configured,
        })
    }

    pub fn generation(&self) -> WorkspaceGeneration {
        self.generation
    }

    pub fn configured(&self) -> &WalkFilter {
        &self.configured
    }

    pub fn decision(&self, rel: &str, is_dir: bool) -> IndexScopeDecision {
        let rel = rel.trim_matches('/');
        if is_vcs_control_path(rel) {
            return IndexScopeDecision::VcsControl;
        }
        let components: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
        if components.iter().any(|part| {
            matches!(*part, ".chan" | ".git" | ".hg" | ".svn") || is_atomic_write_temp_name(part)
        }) {
            return IndexScopeDecision::Exclude(IndexScopeExclusion::Hard);
        }
        let repository = self.repository_ignores.decision(rel, is_dir);
        if let Some(decision) = repository.matched {
            return decision;
        }
        let directory_components = if is_dir {
            components.as_slice()
        } else {
            components
                .get(..components.len().saturating_sub(1))
                .unwrap_or_default()
        };
        if directory_components
            .iter()
            .any(|part| self.configured.is_excluded(part))
        {
            if is_dir && repository.may_reinclude_descendant {
                return IndexScopeDecision::Include;
            }
            return IndexScopeDecision::Exclude(IndexScopeExclusion::Configured);
        }
        IndexScopeDecision::Include
    }

    pub fn includes(&self, rel: &str, is_dir: bool) -> bool {
        self.decision(rel, is_dir) == IndexScopeDecision::Include
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
}

impl chan_report::ReportPathPolicy for IndexScopePolicy {
    fn generation(&self) -> u64 {
        self.generation.get()
    }

    fn includes(&self, rel: &str, is_dir: bool) -> bool {
        IndexScopePolicy::includes(self, rel, is_dir)
    }
}

/// Recursive walker rooted at `root` that:
///   - skips `.git/` and `.chan/` at any depth;
///   - leaves out the atomic writer's reserved temporaries at any depth;
///   - never follows symlinks (`walkdir` default; we set it
///     explicitly so a future maintainer cannot flip it without
///     understanding what they're trading away);
///   - drops non-regular non-directory entries (symlinks, FIFOs,
///     sockets, char/block devices) at iteration time so the
///     listing and the indexer only ever see real files and dirs.
///
/// Per-entry errors are logged and skipped.
pub fn walk_workspace(root: &Path) -> impl Iterator<Item = DirEntry> {
    walk_workspace_with(root, None)
}

/// Variant of `walk_workspace` that additionally skips any directory
/// whose basename is in `filter.excluded_dir_names`. Used by the
/// reindex paths (graph rebuild + index facade). Pass `None` to
/// get the same behavior as `walk_workspace`.
pub fn walk_workspace_filtered<'a>(
    root: &Path,
    filter: &'a WalkFilter,
) -> impl Iterator<Item = DirEntry> + 'a {
    walk_workspace_with(root, Some(filter))
}

/// Recursive workspace walk governed by one generated scope policy.
///
/// [`crate::ListedFiles`] answers per path, with no walk, what the
/// whole-tree listing built on this walk lists as a file, so what this
/// enters and keeps is what it must answer.
pub fn walk_workspace_scoped<'a>(
    root: &'a Path,
    policy: &'a IndexScopePolicy,
) -> impl Iterator<Item = DirEntry> + 'a {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::workspace::listing_limit_test_hooks::record_walk_built(root);
    walk_scoped(root, policy, usize::MAX)
}

/// The scoped walk's first level alone, with no metadata collection. This
/// lets a reader draw the root before descending into its first subtree.
pub fn walk_workspace_level_scoped<'a>(
    root: &'a Path,
    policy: &'a IndexScopePolicy,
) -> impl Iterator<Item = DirEntry> + 'a {
    walk_scoped(root, policy, 1)
}

fn walk_scoped<'a>(
    root: &'a Path,
    policy: &'a IndexScopePolicy,
    depth: usize,
) -> impl Iterator<Item = DirEntry> + 'a {
    WalkDir::new(root)
        .min_depth(1)
        .max_depth(depth)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(move |entry| {
            let Ok(rel) = entry.path().strip_prefix(policy.root()) else {
                return false;
            };
            policy.includes(&rel_path_text(rel), entry.file_type().is_dir())
        })
        .filter_map(|result| match result {
            Ok(entry) => Some(entry),
            Err(error) => {
                tracing::warn!("walkdir error: {error}");
                None
            }
        })
        .filter(|entry| {
            let file_type = entry.file_type();
            file_type.is_dir() || file_type.is_file()
        })
}

/// Every regular file under `walk_from` that the index ingests: inside
/// `policy` and classified as indexable text. Yields the path relative
/// to `root` as [`rel_path_text`] spells it, the key the index and the
/// graph share, beside the walk entry so a caller that needs metadata
/// does not stat again.
pub(crate) fn indexable_rel_files<'a>(
    root: &'a Path,
    walk_from: &'a Path,
    policy: &'a IndexScopePolicy,
) -> impl Iterator<Item = (String, DirEntry)> + 'a {
    walk_workspace_scoped(walk_from, policy)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(move |entry| {
            let rel = rel_path_text(entry.path().strip_prefix(root).ok()?);
            is_indexable_text(&rel).then_some((rel, entry))
        })
}

/// The tree entries of the files [`indexable_rel_files`] yields under `root`,
/// in walk order. Refuses with `ListingTooLarge` once more than `limit` such
/// files arrive: the bound counts the files the index reads, so directories
/// and files it never reads do not fail it. Once `cancel` is set, the next
/// file returns `Cancelled` instead.
pub(crate) fn list_indexable_files(
    root: &Path,
    policy: &IndexScopePolicy,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let files = indexable_rel_files(root, root, policy).map(|(_, entry)| entry);
    tree_entries(root, files, limit, cancel)
}

/// Whether a recursive listing walk keeps `entry`, entering it when it is a
/// directory. The atomic writer's reserved names are left out whatever
/// their type (an in-flight temporary, a create's stage directory), as the
/// one-level listing leaves them out; `.git`, `.chan` and the directories
/// `filter` excludes are not entered.
fn listing_walk_keeps(entry: &DirEntry, filter: Option<&WalkFilter>) -> bool {
    let name = entry.file_name().to_string_lossy();
    if is_atomic_write_temp_name(&name) {
        return false;
    }
    if !entry.file_type().is_dir() {
        return true;
    }
    if name == ".git" || name == ".chan" {
        return false;
    }
    !filter.is_some_and(|filter| filter.is_excluded(&name))
}

fn walk_workspace_with<'a>(
    root: &Path,
    filter: Option<&'a WalkFilter>,
) -> impl Iterator<Item = DirEntry> + 'a {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::workspace::listing_limit_test_hooks::record_walk_built(root);
    WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(move |e| listing_walk_keeps(e, filter))
        .filter_map(|res| match res {
            Ok(e) => Some(e),
            Err(e) => {
                tracing::warn!("walkdir error: {e}");
                None
            }
        })
        .filter(|e| {
            let ft = e.file_type();
            // Keep dirs (we descend into them) and regular files.
            // Drop symlinks (regardless of where they point),
            // devices, sockets, and FIFOs.
            ft.is_dir() || ft.is_file()
        })
}

/// Atomically write `bytes` to `path`. Creates parent directories.
///
/// 1) Capture the target's mode + xattrs if it already exists. The
///    tmpfile we're about to create inherits the umask default, so
///    without this step every overwrite drops the file's mode back
///    to 0600 (or whatever umask gives) and strips xattrs. Editors
///    that rely on Finder tags / SELinux labels / capabilities would
///    silently lose them on every save. Best-effort: a failure to
///    read xattrs (permission, fs without xattr support) is logged
///    and skipped, not an error.
/// 2) Open a NamedTempFile in the same directory as `path`.
/// 3) Write all bytes.
/// 4) fsync the tempfile so the data is durable before the rename.
/// 5) Atomically rename over `path`.
/// 6) Re-apply the captured mode + xattrs. Mode is best-effort
///    (warn-on-failure) for the same reason: an exotic fs that
///    refuses chmod must not block a save.
/// 7) fsync the parent directory so the new dirent is durable too.
///    Without (7), POSIX permits the rename to be lost on power loss
///    even though the file's data was sync'd. ext4/xfs/btrfs/APFS all
///    need this for true atomic-write semantics.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let preserved = capture_metadata(path);
    let mut tmp = tempfile::Builder::new()
        .prefix(atomic_write_temp::PREFIX)
        .rand_bytes(ATOMIC_WRITE_RANDOM)
        .tempfile_in(dir)?;
    use std::io::Write;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    persist_tempfile(tmp, path)?;
    apply_metadata(path, preserved);
    sync_dir(dir)?;
    Ok(())
}

/// How many random characters follow the reserved prefix in the name of an
/// [`atomic_write`] temporary.
const ATOMIC_WRITE_RANDOM: usize = 16;

/// Whether `name` has the exact shape of the temporary [`atomic_write`]
/// makes, and leaves behind when the process dies inside the write: the
/// reserved prefix `.chan-write-` and then sixteen ASCII letters or digits,
/// nothing after. Narrower than the reserved namespace, which is the prefix
/// alone, and disjoint from the names `RootedFs`'s writer and the no-replace
/// fallback give their temporaries, which hold a `-` after the prefix.
pub(crate) fn is_atomic_write_leftover(name: &str) -> bool {
    name.strip_prefix(atomic_write_temp::PREFIX)
        .is_some_and(|random| {
            random.len() == ATOMIC_WRITE_RANDOM
                && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

/// Close `tmp`, clear Windows' temporary attribute, and rename it over `target`
/// via `std::fs::rename`.
///
/// `tmp` must live in `target`'s directory for an atomic rename, and callers
/// must sync `tmp` beforehand and that directory afterward when durability is
/// required. On Windows an open `target` is replaced only when its handle
/// shares delete and the filesystem supports POSIX-style rename; on failure
/// `target` is untouched and `tmp` is removed.
pub fn persist_tempfile(tmp: tempfile::NamedTempFile, target: &Path) -> std::io::Result<()> {
    let kept = tmp.into_temp_path().keep()?;
    // Cannot fail: tempfile makes its paths absolute when it creates them.
    let mut staged = tempfile::TempPath::try_from_path(kept)?;
    std::fs::rename(&staged, target)?;
    staged.disable_cleanup(true);
    Ok(())
}

/// Mode + xattrs captured before an atomic_write that overwrites an
/// existing file. None when the target doesn't exist or when stat
/// fails (we silently start fresh in those cases).
#[cfg(unix)]
#[derive(Clone, PartialEq)]
struct PreservedMeta {
    mode: u32,
    xattrs: Vec<(std::ffi::OsString, Vec<u8>)>,
}

#[cfg(not(unix))]
#[derive(Clone, PartialEq)]
struct PreservedMeta;

#[cfg(unix)]
fn capture_metadata(path: &Path) -> Option<PreservedMeta> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let mode = meta.permissions().mode();
    let xattrs = read_xattrs(path);
    Some(PreservedMeta { mode, xattrs })
}

#[cfg(not(unix))]
fn capture_metadata(_path: &Path) -> Option<PreservedMeta> {
    None
}

#[cfg(unix)]
fn apply_metadata(path: &Path, preserved: Option<PreservedMeta>) {
    use std::os::unix::fs::PermissionsExt;
    let Some(p) = preserved else { return };
    // A read-only mode would deny writes to user attributes on Linux.
    write_xattrs(path, &p.xattrs);
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(p.mode)) {
        tracing::warn!(?path, mode = %format!("{:o}", p.mode), ?e, "atomic_write: chmod failed");
    }
}

#[cfg(not(unix))]
fn apply_metadata(_path: &Path, _preserved: Option<PreservedMeta>) {}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn read_xattrs(path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let names = match xattr::list(path) {
        Ok(it) => it,
        Err(e) => {
            // ENOTSUP is normal on tmpfs/FAT/SMB; don't pollute logs.
            if !matches!(e.raw_os_error(), Some(libc_enotsup) if libc_enotsup == enotsup_errno()) {
                tracing::debug!(?path, ?e, "atomic_write: xattr list failed");
            }
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for name in names {
        match xattr::get(path, &name) {
            Ok(Some(value)) => out.push((name, value)),
            Ok(None) => {}
            Err(e) => tracing::debug!(?path, ?name, ?e, "atomic_write: xattr get failed"),
        }
    }
    out
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn write_xattrs(path: &Path, xattrs: &[(std::ffi::OsString, Vec<u8>)]) {
    for (name, value) in xattrs {
        if let Err(e) = xattr::set(path, name, value) {
            // Re-applying namespaced xattrs (e.g. security.selinux on
            // a fs without SELinux) can fail without that being our
            // fault; best-effort, warn at debug.
            tracing::debug!(?path, ?name, ?e, "atomic_write: xattr set failed");
        }
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn enotsup_errno() -> i32 {
    // ENOTSUP and EOPNOTSUPP share a number on Linux but differ on
    // BSDs; both indicate "filesystem doesn't support xattrs".
    #[cfg(target_os = "linux")]
    {
        95 // ENOTSUP / EOPNOTSUPP on Linux
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd"))]
    {
        45 // ENOTSUP on macOS/BSD
    }
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn read_xattrs(_path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    Vec::new()
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn write_xattrs(_path: &Path, _xattrs: &[(std::ffi::OsString, Vec<u8>)]) {}

/// fsync a directory so a freshly-created or freshly-renamed entry
/// in it becomes durable. Off Unix nothing is synced, and the `not(unix)`
/// variant says what its `Ok(())` does and does not tell a caller.
#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> Result<()> {
    let f = std::fs::File::open(dir)?;
    f.sync_all()?;
    Ok(())
}

/// Off Unix no directory is flushed: this does nothing, and its `Ok(())`
/// says only that nothing failed. A caller may not conclude from it that a
/// name made or moved in `dir` is on stable storage: the name rests on the
/// filesystem's own journaling, which this call does not force.
#[cfg(not(unix))]
pub fn sync_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

/// fsync a single file's data + metadata. Used by callers that
/// produced a file via `fs::copy` (which does NOT fsync) and need
/// it durable before the next ordering point. Off Unix nothing is
/// synced, and the `not(unix)` variant says what its `Ok(())` does and
/// does not tell a caller.
#[cfg(unix)]
pub(crate) fn sync_file(path: &Path) -> Result<()> {
    let f = std::fs::File::open(path)?;
    f.sync_all()?;
    Ok(())
}

/// Off Unix the file is not flushed: this does nothing, and its `Ok(())`
/// says only that nothing failed. A caller may not conclude from it that
/// the file's contents are on stable storage; they are flushed only where
/// the caller syncs the file through a handle of its own.
#[cfg(not(unix))]
pub(crate) fn sync_file(_path: &Path) -> Result<()> {
    Ok(())
}

/// Recursively fsync every regular file under `root`, then fsync
/// `root` itself. Used after a recursive copy (trash move / restore
/// across filesystems) so the whole subtree is durable before we
/// commit a "this is moved" marker. Symlinks and special files inside
/// the tree are skipped: a symlink a restore made again holds nothing
/// of its own to sync, and its name is synced with its folder.
///
/// Best-effort: per-entry walkdir or fsync errors are logged at
/// warn and the walk continues. The caller already wrote the
/// bytes; the worst that a missed fsync does is widen the window
/// in which a power loss could lose data for that one file. A
/// hard error here would abort the surrounding trash op for a
/// single permission-denied entry, which is a worse trade than
/// "the durable barrier is one file weaker than ideal."
#[cfg(unix)]
pub(crate) fn sync_tree(root: &Path) -> Result<()> {
    let mut errors = 0usize;
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(?root, ?e, "sync_tree: walk error; continuing");
                errors += 1;
                continue;
            }
        };
        let ft = entry.file_type();
        let res = if ft.is_file() {
            sync_file(entry.path())
        } else if ft.is_dir() {
            sync_dir(entry.path())
        } else {
            Ok(())
        };
        if let Err(e) = res {
            tracing::warn!(path = ?entry.path(), ?e, "sync_tree: fsync failed; continuing");
            errors += 1;
        }
    }
    if errors > 0 {
        tracing::warn!(?root, errors, "sync_tree: completed with per-entry errors");
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn sync_tree(_root: &Path) -> Result<()> {
    Ok(())
}

/// Human-readable name for a file type, used in error messages and
/// log lines. Covers the unix-only special types behind cfg(unix);
/// other platforms collapse them under "unknown" since std doesn't
/// surface them through `FileType` directly.
pub fn describe_file_kind(ft: &std::fs::FileType) -> &'static str {
    if ft.is_dir() {
        return "directory";
    }
    if ft.is_symlink() {
        return "symlink";
    }
    if ft.is_file() {
        return "regular";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return "fifo";
        }
        if ft.is_socket() {
            return "socket";
        }
        if ft.is_char_device() {
            return "char_device";
        }
        if ft.is_block_device() {
            return "block_device";
        }
    }
    "unknown"
}

/// Reject anything that isn't a regular file. Uses `lstat` semantics
/// (`symlink_metadata`) so a symlink target's kind cannot mask the
/// link itself. Call this before opening a path for read or write
/// so the layer never:
///
///   - blocks forever on a FIFO with no writer;
///   - drains `/dev/zero` or the like into a buffer;
///   - sends ioctl-shaped reads to a char/block device;
///   - follows a symlink and writes through it (atomic_write
///     replaces the symlink itself, but `read_text` and friends
///     would happily resolve through one).
///
/// Returns `Ok(())` when the path is a regular file. `ENOENT`
/// propagates as a normal `Io` error so callers can distinguish
/// "no file" from "wrong file type".
pub fn ensure_regular_file(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    let ft = meta.file_type();
    if ft.is_file() && !ft.is_symlink() {
        return Ok(());
    }
    Err(ChanError::SpecialFile {
        kind: describe_file_kind(&ft).to_string(),
        path: path.to_path_buf(),
    })
}

/// Stricter resolve: lexical `resolve_safe` plus a canonical-form
/// check that the deepest existing ancestor still lives under the
/// canonical workspace root. Catches the case where a mid-path
/// component is a symlink pointing outside the workspace (e.g. a user
/// has `Backup -> /Volumes/external` inside their workspace, and a
/// caller asks to write `Backup/today.md`; we refuse).
///
/// For paths that don't exist yet (typical for create/write), we
/// canonicalize the deepest existing ancestor instead of the leaf.
/// This mirrors what the kernel will do when it walks the path
/// during the actual open call.
///
/// Each call canonicalizes the workspace root. Hot-path callers that
/// hold a long-lived `Workspace` should use `resolve_safe_strict_canon`
/// with a cached canonical root instead, so cloud-synced workspace
/// roots (iCloud / Google Workspace / Dropbox) do not pay an FS-provider
/// round trip on every read or write.
pub fn resolve_safe_strict(root: &Path, requested: &str) -> Result<PathBuf> {
    let root_canon = root
        .canonicalize()
        .map_err(|e| ChanError::io_with_context(e, "canonicalize workspace root"))?;
    resolve_safe_strict_canon(root, &root_canon, requested)
}

/// Same gate as `resolve_safe_strict` but takes a pre-canonicalized
/// workspace root so the caller doesn't pay a `canonicalize` syscall on
/// every entry point. The canonical root MUST be the canonicalize
/// of `root`; passing anything else lets paths escape the sandbox.
pub fn resolve_safe_strict_canon(
    root: &Path,
    root_canon: &Path,
    requested: &str,
) -> Result<PathBuf> {
    let joined = resolve_safe(root, requested)?;

    // Find the deepest ancestor of `joined` that already exists,
    // canonicalize it, and check it stays under root_canon.
    let mut probe: &Path = &joined;
    let canon_ancestor = loop {
        match probe.canonicalize() {
            Ok(c) => break c,
            // Non-existent leaves are valid create targets, so check their
            // deepest existing ancestor. Any other canonicalization error
            // makes containment unknowable and is refused.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match probe.parent() {
                Some(p) => probe = p,
                // We walked past the workspace root without finding
                // anything that canonicalizes; treat as escape.
                None => return Err(ChanError::SymlinkEscape(joined)),
            },
            Err(_) => return Err(ChanError::SymlinkEscape(joined)),
        }
    };

    if !canon_ancestor.starts_with(root_canon) {
        return Err(ChanError::SymlinkEscape(joined));
    }
    Ok(joined)
}

/// Whether a component belongs to chan's reserved namespace: a name that
/// begins with the atomic writer's prefix, `.chan-write-` (its temporaries
/// and stage directories), or with `.chan-trash-del-`, the hidden name a
/// folder or file takes for the moment it is being moved to the trash. The
/// prefix alone decides, case-sensitively. Reserved files and directory
/// subtrees are hidden from directory listings, recursive listing walks,
/// indexing, watch events and copies, including leftovers from an
/// interrupted writer or move.
pub fn is_atomic_write_temp_name(name: &str) -> bool {
    name.starts_with(atomic_write_temp::PREFIX) || name.starts_with(crate::trash::TOMBSTONE_PREFIX)
}

/// Validate a request rel-path for use with the cap-std sandboxed
/// `Dir`. Strips a leading `/`, refuses empty / `..` traversal /
/// absolute paths, and returns a `PathBuf` of pure `Component::Normal`
/// segments. cap-std performs the actual TOCTOU-free walk; this
/// helper just gives us cleaner error variants than mapping
/// cap-std's generic `io::Error`s.
pub fn validate_rel(requested: &str) -> Result<PathBuf> {
    if requested.contains('\0') {
        return Err(ChanError::PathEscape);
    }
    let trimmed = requested.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(ChanError::PathEmpty);
    }
    let raw = Path::new(trimmed);
    let mut out = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => return Err(ChanError::PathEscape),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ChanError::PathEmpty);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
enum AtomicStreamFailure {
    TooLarge {
        kind: &'static str,
        size: u64,
        limit: u64,
    },
    InvalidUtf8,
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
}

impl AtomicStreamFailure {
    fn error(&self) -> ChanError {
        match self {
            Self::TooLarge { kind, size, limit } => ChanError::WriteTooLarge {
                kind,
                size: *size,
                limit: *limit,
            },
            Self::InvalidUtf8 => ChanError::Io("invalid UTF-8 in streamed text write".to_string()),
            Self::Io { kind, message } => std::io::Error::new(*kind, message.clone()).into(),
        }
    }
}

struct AtomicStreamSink<P: std::ops::Deref<Target = cap_std::fs::Dir>> {
    tmp: Option<AtomicWriteTemp<P>>,
    kind: AtomicWriteKind,
    limit: u64,
    written: u64,
    validate_utf8: bool,
    utf8_tail: Vec<u8>,
    failure: Option<AtomicStreamFailure>,
}

impl<P: std::ops::Deref<Target = cap_std::fs::Dir>> AtomicStreamSink<P> {
    fn new(
        tmp: AtomicWriteTemp<P>,
        kind: AtomicWriteKind,
        limit: u64,
        validate_utf8: bool,
    ) -> Self {
        Self {
            tmp: Some(tmp),
            kind,
            limit,
            written: 0,
            validate_utf8,
            utf8_tail: Vec::new(),
            failure: None,
        }
    }

    fn fail(&mut self, failure: AtomicStreamFailure) -> ChanError {
        let error = failure.error();
        self.failure = Some(failure);
        error
    }

    fn validate_chunk_utf8(&mut self, chunk: &[u8]) -> Result<()> {
        let mut offset = 0usize;
        if !self.utf8_tail.is_empty() {
            let width = utf8_sequence_width(self.utf8_tail[0])
                .ok_or_else(|| self.fail(AtomicStreamFailure::InvalidUtf8))?;
            let needed = width.saturating_sub(self.utf8_tail.len());
            if chunk.len() < needed {
                self.utf8_tail.extend_from_slice(chunk);
                return Ok(());
            }
            let mut sequence = [0u8; 4];
            sequence[..self.utf8_tail.len()].copy_from_slice(&self.utf8_tail);
            sequence[self.utf8_tail.len()..width].copy_from_slice(&chunk[..needed]);
            if std::str::from_utf8(&sequence[..width]).is_err() {
                return Err(self.fail(AtomicStreamFailure::InvalidUtf8));
            }
            self.utf8_tail.clear();
            offset = needed;
        }

        match std::str::from_utf8(&chunk[offset..]) {
            Ok(_) => Ok(()),
            Err(error) if error.error_len().is_none() => {
                self.utf8_tail
                    .extend_from_slice(&chunk[offset + error.valid_up_to()..]);
                Ok(())
            }
            Err(_) => Err(self.fail(AtomicStreamFailure::InvalidUtf8)),
        }
    }

    fn finish(&mut self) -> Result<()> {
        if let Some(failure) = &self.failure {
            return Err(failure.error());
        }
        if self.validate_utf8 && !self.utf8_tail.is_empty() {
            return Err(self.fail(AtomicStreamFailure::InvalidUtf8));
        }
        Ok(())
    }

    fn take_temp(&mut self) -> AtomicWriteTemp<P> {
        self.tmp
            .take()
            .expect("atomic stream temp is present until commit")
    }
}

impl<P: std::ops::Deref<Target = cap_std::fs::Dir>> AtomicWriteSink for AtomicStreamSink<P> {
    fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        use std::io::Write;

        if let Some(failure) = &self.failure {
            return Err(failure.error());
        }
        let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        let attempted = self.written.saturating_add(chunk_len);
        if attempted > self.limit {
            return Err(self.fail(AtomicStreamFailure::TooLarge {
                kind: self.kind.label(),
                size: attempted,
                limit: self.limit,
            }));
        }
        if self.validate_utf8 {
            self.validate_chunk_utf8(chunk)?;
        }
        if let Err(error) = self
            .tmp
            .as_mut()
            .expect("atomic stream temp is present until commit")
            .as_file_mut()
            .write_all(chunk)
        {
            return Err(self.fail(AtomicStreamFailure::Io {
                kind: error.kind(),
                message: format!("write: {error}"),
            }));
        }
        self.written = attempted;
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.written
    }

    fn limit(&self) -> u64 {
        self.limit
    }
}

fn utf8_sequence_width(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

/// Publish complete bytes without replacing any existing destination entry,
/// as [`create_stream_in`] publishes them, with nothing run at the publish
/// point and no root to look at ([`PublishPoint::unrooted`]).
#[cfg(test)]
pub(crate) fn atomic_create_in(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    content: &[u8],
    limit: u64,
    validate_utf8: bool,
) -> Result<()> {
    create_stream_in(
        dir,
        rel,
        AtomicWriteKind::Bytes,
        limit,
        validate_utf8,
        &PublishPoint::unrooted(),
        |sink| sink.write_chunk(content),
    )
}

/// The look at the root a [`PublishPoint`] makes, given the root handle a
/// write resolved at its start.
pub(crate) type RootLook<'a> = dyn Fn(&cap_std::fs::Dir) -> Result<bool> + 'a;

/// What a publication meets once its temporary is synced, before its last
/// look at the folder its path names ([`publish_in_named_folder`]): a step,
/// then a look at the root the write began in.
pub(crate) struct PublishPoint<'a> {
    /// Runs first. A test plays another program here, acting after every
    /// earlier look; nothing outside tests.
    pub(crate) step: Box<dyn Fn() + 'a>,
    /// Whether the root the writer is configured with still names `dir`,
    /// the root handle the write resolved at its start, through which its
    /// folders are reached. A root renamed away or replaced is still
    /// reached through that handle, so a publication through it would land
    /// in a tree the writer's root no longer names: `Ok(false)` or an error
    /// publishes nothing.
    pub(crate) root_named: Box<RootLook<'a>>,
}

impl PublishPoint<'static> {
    /// No step, and a root look that always passes: for a directory opened
    /// on its own, which has no configured root path that could name
    /// another directory. Only tests publish so; every writer with a root
    /// publishes through [`crate::rooted_fs::RootedFs`], which looks at it.
    #[cfg(test)]
    pub(crate) fn unrooted() -> Self {
        Self {
            step: Box::new(|| {}),
            root_named: Box::new(|_: &cap_std::fs::Dir| Ok(true)),
        }
    }
}

/// Whether a write that failed may have left anything of itself at its
/// file's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Published {
    /// Nothing of the write can be at the name: it failed before its
    /// publication call was made, or that call refused the name as taken
    /// and exposed nothing.
    No,
    /// The name may hold the write's bytes: the publication call failed in
    /// a way that cannot tell, or it was made and a later step failed (a
    /// sync, the root's check, the final stat).
    Unknown,
}

/// The failure of a write that reports whether it published
/// ([`crate::Workspace::write_text_if_unchanged_reported`]): its error, and
/// whether the file's name may hold anything of it.
#[derive(Debug)]
pub struct WriteFailure {
    pub error: ChanError,
    pub published: Published,
}

impl WriteFailure {
    /// A failure that left nothing of the write at the name.
    pub(crate) fn none(error: ChanError) -> Self {
        Self {
            error,
            published: Published::No,
        }
    }

    /// A failure after which the name may hold the write's bytes.
    pub(crate) fn unknown(error: ChanError) -> Self {
        Self {
            error,
            published: Published::Unknown,
        }
    }
}

/// What a staged commit that reports its publication answers once its
/// publication call returned success ([`crate::Workspace::commit_staged`],
/// [`crate::Workspace::commit_staged_create_only`]); every other end is a
/// [`WriteFailure`].
#[derive(Debug)]
pub enum Committed {
    /// The sync of the file's folder, the root's look and one look at the
    /// name after the publication passed. `stat` is that look's, read from
    /// one handle it opened at the name for reading without following a
    /// link, so no file put at the name between two looks lends its time;
    /// where that open is refused for the file's permissions alone, the look
    /// reads the name's metadata without following a link instead, and
    /// holds no handle. `held` is that handle where it found the file the
    /// write made: a regular file with the device and inode, length and
    /// modification time the temporary's own handle read after its last
    /// sync. A copy into a new file, a look that read no identity, and any
    /// other file at the name hold none.
    Written {
        stat: FileStat,
        held: Option<WrittenFile>,
    },
    /// The publication call returned success, and then the sync of the
    /// file's folder, the root's look or the look at the name failed with
    /// `error` (the root's loss first, where the root is lost): the name may
    /// hold the write's bytes, and nothing here tells whether it does.
    Unconfirmed { error: ChanError },
}

/// The failure of a publication ([`publish_in_named_folder`]), saying
/// beside the write's failure whether the publication call had returned
/// success: a caller that reads only a [`WriteFailure`] takes a failure
/// after that call as [`Published::Unknown`], and the reported staged
/// commit as [`Committed::Unconfirmed`].
#[derive(Debug)]
pub(crate) enum PublishFailure {
    /// A failure before the publication call or of the call itself, with
    /// whether the name may hold anything of the write.
    Call(WriteFailure),
    /// The publication call returned success, and a step after it (the
    /// folder's sync, the climb above it) failed.
    AfterCall(ChanError),
}

impl From<WriteFailure> for PublishFailure {
    fn from(failure: WriteFailure) -> Self {
        Self::Call(failure)
    }
}

impl From<PublishFailure> for WriteFailure {
    fn from(failure: PublishFailure) -> Self {
        match failure {
            PublishFailure::Call(failure) => failure,
            PublishFailure::AfterCall(error) => Self::unknown(error),
        }
    }
}

/// How a write's temporary takes its target's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Publication {
    /// Over whatever has the name.
    Replace,
    /// Only where nothing has the name, by the rename that refuses an
    /// existing destination: a file another program put there since the
    /// caller's look is kept, and the write is [`ChanError::WriteConflict`]
    /// naming that file's time. So is a destination the write created and
    /// copied into, where the filesystem has neither that rename nor hard
    /// links, that another writer replaced, wrote or removed before the copy
    /// was proved.
    CreateOnly,
    /// Only where nothing has the name, as [`CreateOnly`](Self::CreateOnly)
    /// publishes, for a write that creates a new entry: whatever has the
    /// name by then, of any kind, is kept and the write is
    /// [`ChanError::PathAlreadyExists`] naming the path. A destination the
    /// write created and copied into, and lost to another writer before the
    /// copy was proved, exposed bytes at the name, so it is
    /// [`ChanError::WriteConflict`] instead, never a taken name.
    CreateNew,
}

impl Publication {
    /// Whether the publication replaces a file whose mode and extended
    /// attributes the new content takes over. A create replaces nothing:
    /// whatever is at the name when it is looked at belongs to another
    /// writer, and nothing is read from it.
    fn replaces(self) -> bool {
        self == Self::Replace
    }

    /// Rename `tmp`, made in `parent`, to `leaf` there. A create whose name
    /// was taken published nothing: [`ChanError::WriteConflict`] for
    /// [`CreateOnly`](Self::CreateOnly), [`ChanError::PathAlreadyExists`]
    /// for [`CreateNew`](Self::CreateNew). A create that made the
    /// destination and copied into it, and lost it to another writer before
    /// the copy was proved (replaced, written or removed), did expose bytes
    /// at the name: it is [`ChanError::WriteConflict`] for either create,
    /// naming the time of the regular file at the name now, and never a
    /// taken name or a missing path.
    ///
    /// Beside its error it answers whether the name may hold anything of
    /// this write: [`Published::No`] only for a create the name refused as
    /// taken, which exposed nothing; [`Published::Unknown`] for every other
    /// failure of the call, a replacing rename's included.
    ///
    /// A create under [`Durability::ToTop`] takes the name by an arm that
    /// shows the whole file at once (the native call or a hard link) and
    /// never copies into place: where the filesystem has neither, nothing
    /// is made at the name and the write is
    /// [`ChanError::NoReplaceUnsupported`], [`Published::No`].
    fn publish<P: std::ops::Deref<Target = cap_std::fs::Dir>>(
        self,
        tmp: AtomicWriteTemp<P>,
        parent: &cap_std::fs::Dir,
        leaf: &std::ffi::OsStr,
        rel: &Path,
        durability: Durability,
    ) -> std::result::Result<(), WriteFailure> {
        let published = match (self, durability) {
            (Self::Replace, _) => tmp.replace(leaf),
            (Self::CreateOnly | Self::CreateNew, Durability::Folder) => tmp.publish_new(leaf),
            (Self::CreateOnly | Self::CreateNew, Durability::ToTop(_)) => {
                tmp.publish_new_whole(leaf)
            }
        };
        match published {
            Ok(()) => Ok(()),
            Err(error) if crate::no_replace::has_no_whole_arm(&error) => {
                Err(WriteFailure::none(ChanError::NoReplaceUnsupported {
                    path: rel.to_path_buf(),
                }))
            }
            Err(error) if crate::no_replace::was_lost_after_create(&error) => {
                Err(WriteFailure::unknown(ChanError::WriteConflict {
                    current_mtime_ns: current_file_mtime_ns(parent, Path::new(leaf)),
                }))
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => match self {
                Self::CreateOnly => Err(WriteFailure::none(ChanError::WriteConflict {
                    current_mtime_ns: current_file_mtime_ns(parent, Path::new(leaf)),
                })),
                Self::CreateNew => Err(WriteFailure::none(ChanError::PathAlreadyExists(
                    rel_path_text(rel),
                ))),
                Self::Replace => Err(WriteFailure::unknown(map_cap_err(error, rel))),
            },
            Err(error) => Err(WriteFailure::unknown(map_cap_err(error, rel))),
        }
    }
}

/// The modification time of the regular file `name` names under `dir` now,
/// for a conflict to name; `None` for no entry or another kind of entry.
fn current_file_mtime_ns(dir: &cap_std::fs::Dir, name: &Path) -> Option<i64> {
    dir.symlink_metadata(name)
        .ok()
        .filter(|meta| meta.is_file() && !meta.file_type().is_symlink())
        .and_then(|meta| crate::rooted_fs::file_stat_from_cap(&meta).mtime_ns)
}

/// Rename `tmp`, made in `parent`, over `leaf` only while `leaf` still names
/// the file `judgment` saw, unwritten, by a last look made here. The
/// judgment, and with it the handle that pins the judged file, is dropped
/// before the rename, so the rename never meets an open handle of the file
/// it replaces. Anything else at the name (another file, the same file
/// written, a removed name, a symlink, a directory) keeps the name and the
/// write is [`ChanError::WriteConflict`] naming the time of the regular file
/// at the name, if one is; the temporary is removed. Those refusals publish
/// nothing ([`Published::No`]); a failed rename may have
/// ([`Published::Unknown`]).
///
/// A judgment of an observed read ([`FileJudgment::of_read`]) makes that
/// last look through one handle of the name ([`held_file_at`]): the handle
/// must answer the whole file number the judgment's own handle answers,
/// and the length and times the judgment is compared with are read from
/// that same handle after it. A name that is not shown to hold the judged
/// file (nothing there, no regular file, another entry or a link by the
/// time it is opened, an entry that refuses the open, a number that
/// differs or cannot be read) is the same conflict, and publishes nothing.
fn publish_judged<P: std::ops::Deref<Target = cap_std::fs::Dir>>(
    tmp: AtomicWriteTemp<P>,
    judgment: FileJudgment,
    parent: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
    rel: &Path,
) -> std::result::Result<(), WriteFailure> {
    // The judgment's own handle is still open, so its number is no other
    // file's: a handle of the name that answers it holds the judged file.
    let current = match judgment.held_number() {
        Some(held) => held_file_at(parent, leaf, held),
        None => crate::file_identity::file_at(parent, leaf),
    };
    let current = match current {
        Ok(current) => current,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(WriteFailure::none(map_cap_err(error, rel))),
    };
    if !current.is_some_and(|current| judgment.still_holds(&current)) {
        drop(tmp);
        return Err(WriteFailure::none(ChanError::WriteConflict {
            current_mtime_ns: current_file_mtime_ns(parent, Path::new(leaf)),
        }));
    }
    drop(judgment);
    #[cfg(all(test, target_os = "linux"))]
    judged_rename_window::open();
    tmp.replace(leaf)
        .map_err(|error| WriteFailure::unknown(map_cap_err(error, rel)))
}

/// The regular file `leaf` names in `parent`, with its marks, as the last
/// look of a judgment that compares whole numbers reads it
/// ([`FileJudgment::held_number`]): through one handle. The name is opened
/// once, for its metadata alone and with no link followed
/// ([`crate::file_identity::open_entry_at`]); that handle must answer
/// `held`, the whole number the judgment's own handle answers; and the
/// file's length and times are read from that handle after it, last. So the
/// file whose marks are answered is the file whose number was compared,
/// and a write in place made between the two reads is in the marks.
/// `Ok(None)` is a name that is not shown to hold the judged file: nothing
/// there, an entry that is not a regular file, an entry that became
/// another or a link between the look and the open
/// ([`crate::file_identity::changed_at_open`]), an entry that refuses to be
/// opened, another number, and a number that cannot be read on either
/// side. A look at the name that fails, and marks that cannot be read, say
/// nothing of what the name holds and are the error.
fn held_file_at(
    parent: &cap_std::fs::Dir,
    leaf: &std::ffi::OsStr,
    held: std::io::Result<FileNumber>,
) -> std::io::Result<Option<FileId>> {
    use crate::file_identity::{changed_at_open, file_at, file_of_handle, open_entry_at, EntryAt};
    let opened = match open_entry_at(parent, leaf) {
        Ok(EntryAt::File(opened)) => opened,
        Ok(_) => return Ok(None),
        Err(error) if changed_at_open(&error) => return Ok(None),
        // An entry that refuses to be opened is not shown to be the judged
        // file, which was read. The refusal may also be of the look
        // itself, where the folder cannot be searched: a look at the name
        // alone tells the two apart, and its own failure is the error.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return file_at(parent, leaf).map(|_| None);
        }
        Err(error) => return Err(error),
    };
    let named = FileNumber::of_handle(&opened);
    if !matches!((held, named), (Ok(held), Ok(named)) if held == named) {
        return Ok(None);
    }
    move_point!(JudgedStamp)?;
    file_of_handle(&opened)
}

/// Test-only step in a judged publication just before its rename, so a test
/// can look at what the process holds open there; the step runs once, on
/// the thread that set it. Linux only, like the test that reads the
/// process's descriptors through `/proc/self/fd`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod judged_rename_window {
    use std::cell::RefCell;

    type Step = Box<dyn FnOnce()>;

    thread_local! {
        static STEP: RefCell<Option<Step>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(step: impl FnOnce() + 'static) {
        STEP.with(|slot| *slot.borrow_mut() = Some(Box::new(step)));
    }

    pub(super) fn open() {
        if let Some(step) = STEP.with(|slot| slot.borrow_mut().take()) {
            step();
        }
    }
}

/// A test's failure of the directory sync that follows a publication, after
/// the file took its name: the next publication into a folder set here
/// answers that failure instead of syncing. A fault is keyed by the folder's
/// device and inode, so it reaches only writes into that folder, and the
/// guard [`fail_next`](published_dir_sync_faults::fail_next) returns removes
/// a fault no publication met. Compiled for this crate's tests and for
/// downstream test builds that enable `test-hooks`.
#[cfg(all(unix, any(test, feature = "test-hooks")))]
#[doc(hidden)]
pub mod published_dir_sync_faults {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex, PoisonError};

    static FAULTS: LazyLock<Mutex<HashSet<(u64, u64)>>> = LazyLock::new(Default::default);

    /// Removes its fault if no publication met it.
    pub struct FaultGuard((u64, u64));

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.0);
        }
    }

    /// Fail the directory sync of the next publication into `folder`.
    pub fn fail_next(folder: &std::path::Path) -> std::io::Result<FaultGuard> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(folder)?;
        let key = (meta.dev(), meta.ino());
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
        Ok(FaultGuard(key))
    }

    /// Whether a fault was set for `dir`, which taking it clears.
    pub(super) fn take(dir: &cap_std::fs::Dir) -> bool {
        use cap_std::fs::MetadataExt as _;
        let Ok(meta) = dir.dir_metadata() else {
            return false;
        };
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(meta.dev(), meta.ino()))
    }
}

/// A test's view of the syncs and publication calls a streamed write and a
/// look's sync ([`crate::LookedFile::sync_as_read`]) make, in the order they
/// make them, and its faults in them. An observer registered by [`observe`] is called on
/// the thread that makes the operation, synchronously and just before it,
/// for each directory sync, each file sync and each publication call (the
/// call that gives the temporary the file's name), with the device and
/// inode of the directory or file; an `Err` it answers is that operation's
/// failure, and the operation is not made. Observers see the operations of
/// every test in the process, so a test keeps the ones on the nodes of its
/// own tree ([`node`]). Compiled for this crate's tests and for downstream
/// test builds that enable `test-hooks`.
#[cfg(all(unix, any(test, feature = "test-hooks")))]
#[doc(hidden)]
pub mod durability_hooks {
    use std::ffi::OsString;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};

    /// A directory or a file, by device and inode.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct Node {
        pub dev: u64,
        pub ino: u64,
    }

    /// One operation, met just before it is made.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Op {
        /// A sync of this directory.
        SyncDir(Node),
        /// A sync of this file, through a handle already open.
        SyncFile(Node),
        /// The publication call that gives a temporary the name `leaf` in
        /// the directory `dir`.
        Publish { dir: Node, leaf: OsString },
    }

    type Observer = Arc<dyn Fn(&Op) -> io::Result<()> + Send + Sync>;

    static OBSERVERS: LazyLock<Mutex<Vec<(u64, Observer)>>> = LazyLock::new(Default::default);
    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// Unregisters its observer when it drops.
    pub struct ObserverGuard(u64);

    impl Drop for ObserverGuard {
        fn drop(&mut self) {
            OBSERVERS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(id, _)| *id != self.0);
        }
    }

    /// Call `observer` for every operation from now until the guard drops.
    #[must_use = "the observer is unregistered when the guard drops"]
    pub fn observe(
        observer: impl Fn(&Op) -> io::Result<()> + Send + Sync + 'static,
    ) -> ObserverGuard {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        OBSERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, Arc::new(observer)));
        ObserverGuard(id)
    }

    /// The device and inode of what `path` names, without following a final
    /// symlink.
    pub fn node(path: &Path) -> io::Result<Node> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path)?;
        Ok(Node {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    pub(crate) fn node_of(meta: &cap_std::fs::Metadata) -> Node {
        use cap_std::fs::MetadataExt as _;
        Node {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    /// Meet `op`: every observer registered now, in the order they were
    /// registered, until one answers an error. The registry's lock is not
    /// held while an observer runs.
    pub(crate) fn meet(op: Op) -> io::Result<()> {
        let observers: Vec<Observer> = OBSERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(_, observer)| Arc::clone(observer))
            .collect();
        observers.iter().try_for_each(|observer| observer(&op))
    }

    /// Meet the sync of the directory `dir`.
    pub(crate) fn sync_dir(dir: &cap_std::fs::Dir) -> io::Result<()> {
        meet(Op::SyncDir(node_of(&dir.dir_metadata()?)))
    }

    /// Meet the sync of the open file `file`.
    pub(crate) fn sync_file(file: &cap_std::fs::File) -> io::Result<()> {
        meet(Op::SyncFile(node_of(&file.metadata()?)))
    }

    /// [`sync_file`] for a `std` handle.
    pub(crate) fn sync_std_file(file: &std::fs::File) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = file.metadata()?;
        meet(Op::SyncFile(Node {
            dev: meta.dev(),
            ino: meta.ino(),
        }))
    }

    /// Meet the publication call that names `leaf` in `dir`.
    pub(crate) fn publish(dir: &cap_std::fs::Dir, leaf: &std::ffi::OsStr) -> io::Result<()> {
        meet(Op::Publish {
            dir: node_of(&dir.dir_metadata()?),
            leaf: leaf.to_os_string(),
        })
    }
}

/// How a staged write ends.
enum Ending {
    Publish(Publication),
    Judged(FileJudgment),
}

impl Ending {
    fn replaces(&self) -> bool {
        match self {
            Self::Publish(publication) => publication.replaces(),
            Self::Judged(_) => true,
        }
    }

    /// The judgment of a judged replace, whose file the replace takes its
    /// mode and attributes from.
    fn judgment(&self) -> Option<&FileJudgment> {
        match self {
            Self::Publish(_) => None,
            Self::Judged(judgment) => Some(judgment),
        }
    }

    fn publish<P: std::ops::Deref<Target = cap_std::fs::Dir>>(
        self,
        tmp: AtomicWriteTemp<P>,
        parent: &cap_std::fs::Dir,
        leaf: &std::ffi::OsStr,
        rel: &Path,
        durability: Durability,
    ) -> std::result::Result<(), WriteFailure> {
        match self {
            Self::Publish(publication) => publication.publish(tmp, parent, leaf, rel, durability),
            Self::Judged(judgment) => publish_judged(tmp, judgment, parent, leaf, rel),
        }
    }
}

/// The end every publication shares, in this order: the temporary is
/// synced (by the caller), the step of `point` runs, the root look of
/// `point` asks whether the configured root still names `dir`, the folder
/// `rel` names under `dir` must be the folder the temporary was made in,
/// and only then does `ending` judge the leaf or take the name in `parent`
/// (that folder's handle), which is synced after. The root is looked at
/// first because `dir` reaches its tree however that tree was moved: a
/// root renamed away still holds the folder the temporary was made in. A
/// root no longer named, or a path that by then names another folder,
/// none, or an entry that is not a folder, publishes nothing and answers
/// `Ok(false)` (a root look that fails answers its error): the temporary
/// is removed through the handle it was made under, and nothing else in
/// either folder is touched. What stays open is the step between the
/// looks and the rename. After the folder's sync, `durability` says what
/// else is synced ([`Durability::ToTop`] climbs from `parent`, the handle
/// the temporary was made and renamed in).
///
/// A failure answers whether the name may hold anything of the write: a
/// look's failure published nothing, the publication call answers for
/// itself ([`Publication::publish`]), and a failure after that call
/// returned success follows a published name
/// ([`PublishFailure::AfterCall`]).
#[allow(clippy::too_many_arguments)]
fn publish_in_named_folder<P: std::ops::Deref<Target = cap_std::fs::Dir>>(
    tmp: AtomicWriteTemp<P>,
    dir: &cap_std::fs::Dir,
    parent: &cap_std::fs::Dir,
    rel: &Path,
    leaf: &std::ffi::OsStr,
    ending: Ending,
    durability: Durability,
    point: &PublishPoint<'_>,
) -> std::result::Result<bool, PublishFailure> {
    (point.step)();
    let named = (point.root_named)(dir)
        .and_then(|root| Ok(root && named_folder(dir, rel, tmp.parent())?.is_some()))
        .map_err(WriteFailure::none)?;
    if !named {
        drop(tmp);
        return Ok(false);
    }
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    durability_hooks::publish(parent, leaf)
        .map_err(|error| WriteFailure::unknown(map_cap_err(error, rel)))?;
    ending.publish(tmp, parent, leaf, rel, durability)?;
    sync_published_folder(parent).map_err(PublishFailure::AfterCall)?;
    durability
        .sync_above(parent, rel)
        .map_err(PublishFailure::AfterCall)?;
    Ok(true)
}

/// Sync `folder`, which a publication just gave a file's name in.
fn sync_published_folder(folder: &cap_std::fs::Dir) -> Result<()> {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    if published_dir_sync_faults::take(folder) {
        return Err(ChanError::io_with_context(
            std::io::Error::other("injected directory sync failure"),
            "fsync dir",
        ));
    }
    sync_dir_observed(folder)
}

/// Sync the directory `dir`, meeting the durability seam first.
pub(crate) fn sync_dir_observed(dir: &cap_std::fs::Dir) -> Result<()> {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    durability_hooks::sync_dir(dir)
        .map_err(|error| ChanError::io_with_context(error, "fsync dir"))?;
    sync_dir_handle(dir)
}

/// Sync the open file `file`, data and metadata, meeting the durability seam
/// first.
pub(crate) fn sync_file_observed(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    durability_hooks::sync_std_file(file)?;
    file.sync_all()
}

/// How far a publication proves the place of the file it named.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Durability {
    /// The file's folder is synced, as every writer syncs it.
    Folder,
    /// The file's folder, then every directory above it up to and with
    /// `top`, met by a [`climb`] from the folder the file was named in; a
    /// climb that does not meet `top` fails the write with nothing above
    /// the folder synced. After the last sync the climb is made again
    /// ([`climb_still_meets`]), and a directory above the folder replaced
    /// while the climb was synced, by one that now holds the folder, fails
    /// the write after its publication: the name was taken, and the chain
    /// that makes it durable is not the chain synced. Off Unix nothing above
    /// the folder is synced and no climb is made: a directory sync is no
    /// call there. A create takes its name whole or not at all, never by a
    /// copy into place ([`Publication::publish`]).
    ToTop(ClimbTop),
}

impl Durability {
    /// What this durability syncs above `folder`, the folder the file
    /// `rel` was just named in and synced.
    fn sync_above(self, folder: &cap_std::fs::Dir, rel: &Path) -> Result<()> {
        match self {
            Self::Folder => Ok(()),
            #[cfg(unix)]
            Self::ToTop(top) => {
                let synced = sync_climb_to(folder, top, rel)?;
                climb_still_meets(folder, top, &synced, rel)
            }
            #[cfg(not(unix))]
            Self::ToTop(_) => {
                let _ = (folder, rel);
                Ok(())
            }
        }
    }
}

/// The directory a [`climb`] stops at: a capability root's device and inode
/// ([`crate::rooted_fs::RootedFs::climb_top`]). Off Unix it carries
/// nothing, since no climb is made there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClimbTop {
    #[cfg(unix)]
    pub(crate) dev: u64,
    #[cfg(unix)]
    pub(crate) ino: u64,
}

/// The directories above a directory handle, opened one by one through
/// `..` ([`climb`]).
#[cfg(unix)]
pub(crate) struct Climb {
    /// Each directory opened, nearest first, the top last when it was met.
    /// The handles are open, not yet synced.
    pub(crate) dirs: Vec<cap_std::fs::Dir>,
    /// How the climb ended.
    pub(crate) end: ClimbEnd,
}

/// How a [`climb`] ended.
#[cfg(unix)]
#[derive(Debug)]
pub(crate) enum ClimbEnd {
    /// The top was met: it is the last directory opened, or the start
    /// itself when nothing was opened.
    Met,
    /// The climb reached the top of the whole directory tree, a directory
    /// whose parent is itself, without meeting the top.
    TreeTop,
    /// A parent could not be opened, or its identity read, before the top
    /// was met.
    Failed(std::io::Error),
}

/// Open the directories above `from`, nearest first, up to and with the
/// directory `top` names, and answer them with how the climb ended. With no
/// `top`, the climb goes on to the top of the whole directory tree or to a
/// parent it cannot open, and never ends in [`ClimbEnd::Met`]. Each
/// parent is opened from the handle below it through `..` (cap-std refuses
/// `..`), as a directory, without following a link, close-on-exec, and is
/// compared with `top` by the device and inode of its own handle, so the
/// directories climbed are the ones `from` really lies in, also where `from`
/// was reached through a symlink. Nothing is synced: that is the caller's
/// step, and a caller that needs every directory up to `top` proven syncs
/// only once the climb ended in [`ClimbEnd::Met`]. No root is adopted on the
/// way: a directory that is not `top` by device and inode is climbed past.
#[cfg(unix)]
pub(crate) fn climb(from: &cap_std::fs::Dir, top: Option<ClimbTop>) -> Climb {
    use cap_std::fs::MetadataExt as _;
    use rustix::fs::{openat, Mode, OFlags};

    let node = |dir: &cap_std::fs::Dir| dir.dir_metadata().map(|meta| (meta.dev(), meta.ino()));
    let top = top.map(|top| (top.dev, top.ino));
    let mut dirs: Vec<cap_std::fs::Dir> = Vec::new();
    let mut below = match node(from) {
        Ok(below) => below,
        Err(error) => {
            return Climb {
                dirs,
                end: ClimbEnd::Failed(error),
            }
        }
    };
    if Some(below) == top {
        return Climb {
            dirs,
            end: ClimbEnd::Met,
        };
    }
    loop {
        let current = dirs.last().unwrap_or(from);
        let opened = openat(
            current,
            "..",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        );
        let parent = match opened {
            Ok(fd) => cap_std::fs::Dir::from_std_file(std::fs::File::from(fd)),
            Err(errno) => {
                return Climb {
                    dirs,
                    end: ClimbEnd::Failed(errno.into()),
                }
            }
        };
        let above = match node(&parent) {
            Ok(above) => above,
            Err(error) => {
                return Climb {
                    dirs,
                    end: ClimbEnd::Failed(error),
                }
            }
        };
        if above == below {
            return Climb {
                dirs,
                end: ClimbEnd::TreeTop,
            };
        }
        dirs.push(parent);
        if Some(above) == top {
            return Climb {
                dirs,
                end: ClimbEnd::Met,
            };
        }
        below = above;
    }
}

/// Sync every directory above `folder`, the folder the file `rel` was named
/// in, up to and with `top`: all are opened first ([`climb`]), and only a
/// climb that met `top` syncs anything, nearest first. A climb that did not
/// meet it, and a sync that fails, is the error. The answer is the
/// directories synced, nearest first, for [`climb_still_meets`].
#[cfg(unix)]
pub(crate) fn sync_climb_to(
    folder: &cap_std::fs::Dir,
    top: ClimbTop,
    rel: &Path,
) -> Result<Vec<cap_std::fs::Dir>> {
    let climb = climb(folder, Some(top));
    match climb.end {
        ClimbEnd::Met => {}
        ClimbEnd::TreeTop => {
            return Err(ChanError::Io(format!(
                "the folder of {} is no longer under the workspace root: its parents reach the \
                 top of the directory tree without meeting the workspace root",
                rel.display()
            )))
        }
        ClimbEnd::Failed(error) => {
            return Err(ChanError::io_with_context(
                error,
                format!(
                    "open a parent of the folder of {} on its way to the workspace root",
                    rel.display()
                ),
            ))
        }
    }
    for dir in &climb.dirs {
        sync_dir_observed(dir)?;
    }
    Ok(climb.dirs)
}

/// Climb from `folder` once more ([`climb`]) and require the directories it
/// meets on its way to `top` to be `synced`, the directories a
/// [`sync_climb_to`] from `folder` synced: each the one at the same depth by
/// device and inode, as many, in the same order. A directory above `folder`
/// moved and replaced while the climb was synced, by one that now holds
/// `folder` or a directory above it, is met here in place of the one that
/// was synced, whose entries no longer lead to `folder`. A difference, a
/// climb that does not meet `top`, and an identity that cannot be read, is
/// the error.
#[cfg(unix)]
pub(crate) fn climb_still_meets(
    folder: &cap_std::fs::Dir,
    top: ClimbTop,
    synced: &[cap_std::fs::Dir],
    rel: &Path,
) -> Result<()> {
    let climb = climb(folder, Some(top));
    let met = match climb.end {
        ClimbEnd::Met => climb.dirs.len() == synced.len(),
        ClimbEnd::TreeTop => false,
        ClimbEnd::Failed(error) => {
            return Err(ChanError::io_with_context(
                error,
                format!(
                    "open a parent of the folder of {} again on its way to the workspace root",
                    rel.display()
                ),
            ))
        }
    };
    let mut same = met;
    for (now, then) in climb.dirs.iter().zip(synced) {
        same = same && same_dir(now, then).map_err(|error| map_cap_err(error, rel))?;
    }
    if same {
        return Ok(());
    }
    Err(ChanError::Io(format!(
        "the folders above the folder of {} changed while they were synced: the climb to the \
         workspace root no longer meets the directories it synced",
        rel.display()
    )))
}

/// The folder `rel`'s path names under `dir` now, when it is `made_in`, the
/// folder a temporary was made in. A folder on the way that is gone, or is
/// a file now, names none.
pub(crate) fn named_folder(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    made_in: &cap_std::fs::Dir,
) -> Result<Option<cap_std::fs::Dir>> {
    let named = match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => dir.open_dir(parent),
        None => dir.try_clone(),
    };
    let named = match named {
        Ok(named) => named,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(map_cap_err(error, rel)),
    };
    let same = same_dir(made_in, &named).map_err(|e| map_cap_err(e, rel))?;
    Ok(same.then_some(named))
}

/// [`stream_and_publish_in`] with nothing run at the publish point and no
/// root to look at ([`PublishPoint::unrooted`]), for a directory opened on
/// its own.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn atomic_write_stream_in<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    publication: Publication,
    feed: F,
) -> Result<()>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    stream_and_publish_in(
        dir,
        rel,
        destination,
        kind,
        limit,
        validate_utf8,
        publication,
        &PublishPoint::unrooted(),
        feed,
    )
}

/// Create `rel` under `dir` from `feed`, as [`stream_and_publish_in`]
/// writes, published [`Publication::CreateNew`]: the body is complete and
/// synced in a temporary beside the target before the name is taken, and an
/// entry that has the name by then is kept and the write is
/// [`ChanError::PathAlreadyExists`]. `point` is met just before the last
/// look at the folder the path names and the publication.
pub(crate) fn create_stream_in<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    point: &PublishPoint<'_>,
    feed: F,
) -> Result<()>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    stream_and_publish_in(
        dir,
        rel,
        AtomicWriteDestination::Create,
        kind,
        limit,
        validate_utf8,
        Publication::CreateNew,
        point,
        feed,
    )
}

/// Stream `feed` into a temporary in the folder `rel` names under `dir`,
/// sync it and publish it as `publication` says, in one call, meeting
/// `point` first ([`publish_in_named_folder`]). A body whose root or folder
/// is not the one named by then publishes nothing and is
/// [`ChanError::WriteConflict`], naming the time of the regular file at the
/// path then, if one is.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_and_publish_in<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    publication: Publication,
    point: &PublishPoint<'_>,
    feed: F,
) -> Result<()>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    stream_and_publish_as(
        dir,
        rel,
        destination,
        kind,
        limit,
        validate_utf8,
        publication,
        Durability::Folder,
        point,
        feed,
    )
    .map_err(|failure| failure.error)
}

/// [`stream_and_publish_in`], answering beside a failure whether the name
/// may hold anything of the write: every failure before the publication
/// call (the folders, the temporary's creation, its body and its sync, the
/// publish point and its looks) is [`Published::No`], and the publication
/// call and what follows it answer as [`publish_in_named_folder`] says,
/// `durability` saying what is synced after the file's folder.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_and_publish_as<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    publication: Publication,
    durability: Durability,
    point: &PublishPoint<'_>,
    feed: F,
) -> std::result::Result<(), WriteFailure>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            dir.create_dir_all(parent)
                .map_err(|e| WriteFailure::none(map_cap_err(e, rel)))?;
        }
    }
    // Holding the parent keeps publication on the temporary's filesystem.
    let parent = rel.parent().filter(|p| !p.as_os_str().is_empty());
    let parent_dir;
    let target_dir: &cap_std::fs::Dir = match parent {
        Some(p) => {
            parent_dir = dir
                .open_dir(p)
                .map_err(|e| WriteFailure::none(map_cap_err(e, rel)))?;
            &parent_dir
        }
        None => dir,
    };
    stream_and_publish_into(
        dir,
        target_dir,
        rel,
        destination,
        kind,
        limit,
        validate_utf8,
        publication,
        durability,
        point,
        feed,
    )
}

/// [`stream_and_publish_as`] into `folder`, a handle of the folder `rel`
/// names under `dir` that the caller opened and holds: no folder is made or
/// opened by the path, the temporary is made in `folder` and takes its name
/// there, and only while the path still names `folder` once the temporary
/// is synced ([`publish_in_named_folder`]). A path that by then names
/// another folder, or none, publishes nothing and is
/// [`ChanError::WriteConflict`], [`Published::No`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_and_publish_into<F>(
    dir: &cap_std::fs::Dir,
    folder: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    publication: Publication,
    durability: Durability,
    point: &PublishPoint<'_>,
    feed: F,
) -> std::result::Result<(), WriteFailure>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    let leaf = rel
        .file_name()
        .ok_or_else(|| WriteFailure::none(ChanError::PathEmpty))?;
    let preserved = if publication.replaces() {
        capture_metadata_in(folder, Path::new(leaf), None)
    } else {
        None
    };
    let tmp = AtomicWriteTemp::new(folder, destination)
        .map_err(|e| WriteFailure::none(map_cap_err(e, rel)))?;
    let mut sink = AtomicStreamSink::new(tmp, kind, limit, validate_utf8);
    feed(&mut sink).map_err(WriteFailure::none)?;
    sink.finish().map_err(WriteFailure::none)?;
    let tmp = sink
        .tmp
        .as_ref()
        .expect("atomic stream temp is present until commit");
    apply_metadata_in(tmp.as_file(), rel, preserved);
    sync_temp(tmp.as_file()).map_err(WriteFailure::none)?;
    let tmp = sink.take_temp();
    let ending = Ending::Publish(publication);
    if publish_in_named_folder(tmp, dir, folder, rel, leaf, ending, durability, point)
        .map_err(WriteFailure::from)?
    {
        return Ok(());
    }
    Err(WriteFailure::none(ChanError::WriteConflict {
        current_mtime_ns: current_file_mtime_ns(dir, rel),
    }))
}

/// Sync a write's temporary, meeting the durability seam first.
pub(crate) fn sync_temp(file: &cap_std::fs::File) -> Result<()> {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    durability_hooks::sync_file(file).map_err(|e| ChanError::io_with_context(e, "fsync tmp"))?;
    file.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync tmp"))
}

/// Give a disposable cache its name by the same replacing rename as the
/// durable writer, deliberately leaving both the file and folder unsynced.
pub(crate) fn publish_cache(
    tmp: AtomicWriteTemp<&cap_std::fs::Dir>,
    leaf: &std::ffi::OsStr,
) -> std::io::Result<()> {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    durability_hooks::publish(tmp.parent(), leaf)?;
    tmp.replace(leaf)
}

/// Give a new record its name `leaf`, in the directory `tmp` was made in,
/// only where nothing has that name, by a call that shows the whole file at
/// once or nothing: the temporary's handle is closed, and then the
/// no-replace rename, or a hard link and an unlink of the temporary's name,
/// never a copy into place ([`crate::no_replace::publish_whole`]). A name
/// that is taken refuses with `ErrorKind::AlreadyExists`, and a filesystem
/// with neither call with [`crate::no_replace::has_no_whole_arm`]; either
/// makes nothing at `leaf`, and the temporary is removed. Where the name is
/// given by a hard link, the temporary's name is unlinked afterwards, while
/// it still holds the temporary; an unlink that fails is logged and changes
/// nothing else: the record is published, the answer is success, and the
/// temporary is left as a second name of the record. Nothing is synced
/// here: the caller syncs the temporary before and the directory after.
pub(crate) fn publish_whole_new(
    tmp: AtomicWriteTemp<&cap_std::fs::Dir>,
    leaf: &std::ffi::OsStr,
) -> std::io::Result<()> {
    tmp.publish_new_whole(leaf)
}

/// A streamed write held in its temporary beside its target, not yet
/// published: [`stream_and_publish_in`] in two steps, so its caller can do
/// what must come between the body and the publication (take a lock, judge
/// the write) on another thread. Dropping it unpublished removes the
/// temporary.
pub(crate) struct StagedStream {
    tmp: AtomicWriteTemp<Box<cap_std::fs::Dir>>,
    rel: PathBuf,
    leaf: std::ffi::OsString,
    /// The mode and extended attributes an ahead sync last gave the
    /// temporary, which it carries from then on
    /// ([`StagedStream::sync_ahead`]): the record by which a later ahead
    /// sync or the commit removes from it each of those attributes the file
    /// no longer has.
    applied: Option<PreservedMeta>,
    /// Whether the temporary was synced ahead and not written since.
    synced: bool,
    /// Whether an ahead sync failed, by its sync of the temporary or by an
    /// attribute it could not show removed, which spends the stage
    /// ([`spent_stage`]).
    spent: bool,
}

/// The answer to every later sync or commit of a staged write a sync of
/// whose temporary failed: a second `fsync` after a failed one can answer
/// success without the data having reached the disk, since the kernel may
/// have dropped the dirty pages and reported the error once, so such a
/// temporary is never synced again or published. An ahead sync that could
/// not show an attribute removed spends its stage the same way, since its
/// temporary carries an attribute the file no longer has.
fn spent_stage() -> ChanError {
    ChanError::io_with_context(
        std::io::Error::other("an earlier sync of the staged temporary failed"),
        "fsync tmp",
    )
}

/// Which commit an ahead sync readies a staged temporary for
/// ([`StagedStream::sync_ahead`]).
pub(crate) enum Ahead<'a> {
    /// One that creates its file: nothing is taken from what is at the name.
    Create,
    /// One that replaces the regular file at the name.
    Replace,
    /// One that replaces the file this judgment judged.
    Judged(&'a FileJudgment),
}

/// A staged write's temporary, made in the folder its path names and not
/// yet fed ([`open_stage_in`]). Dropping it removes the temporary.
pub(crate) struct OpenStream {
    tmp: AtomicWriteTemp<Box<cap_std::fs::Dir>>,
    rel: PathBuf,
    leaf: std::ffi::OsString,
}

/// Stream `feed` into a temporary beside `rel` under `dir`, as
/// [`stream_and_publish_in`] does, and stop short of publishing it.
pub(crate) fn stage_atomic_stream_in<F>(
    dir: &cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
    kind: AtomicWriteKind,
    limit: u64,
    validate_utf8: bool,
    feed: F,
) -> Result<StagedStream>
where
    F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
{
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            dir.create_dir_all(parent)
                .map_err(|e| map_cap_err(e, rel))?;
        }
    }
    let parent = match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(p) => dir.open_dir(p).map_err(|e| map_cap_err(e, rel))?,
        None => dir.try_clone().map_err(|e| map_cap_err(e, rel))?,
    };
    open_stage_in(parent, rel, destination)?.feed(kind, limit, validate_utf8, feed)
}

/// Make the temporary of a staged write of `rel` in `folder`, a handle of
/// the folder `rel` names that the caller opened: no folder is made or
/// opened by the path, and nothing is fed. The temporary owns `folder`'s
/// handle from then on, so publication renames it in the directory it was
/// made in, and only while the path still names that directory
/// ([`StagedStream::commit_in`]).
pub(crate) fn open_stage_in(
    folder: cap_std::fs::Dir,
    rel: &Path,
    destination: AtomicWriteDestination,
) -> Result<OpenStream> {
    let leaf = rel.file_name().ok_or(ChanError::PathEmpty)?.to_os_string();
    let tmp =
        AtomicWriteTemp::new(Box::new(folder), destination).map_err(|e| map_cap_err(e, rel))?;
    Ok(OpenStream {
        tmp,
        rel: rel.to_path_buf(),
        leaf,
    })
}

impl OpenStream {
    /// Stream `feed` into the temporary through a sink that holds the body
    /// to `limit` and, with `validate_utf8`, to UTF-8, as
    /// [`stream_and_publish_in`] streams a body, and stop short of
    /// publishing it. A feed that fails removes the temporary.
    pub(crate) fn feed<F>(
        self,
        kind: AtomicWriteKind,
        limit: u64,
        validate_utf8: bool,
        feed: F,
    ) -> Result<StagedStream>
    where
        F: FnOnce(&mut dyn AtomicWriteSink) -> Result<()>,
    {
        let Self { tmp, rel, leaf } = self;
        let mut sink = AtomicStreamSink::new(tmp, kind, limit, validate_utf8);
        feed(&mut sink)?;
        sink.finish()?;
        Ok(StagedStream {
            tmp: sink.take_temp(),
            rel,
            leaf,
            applied: None,
            synced: false,
            spent: false,
        })
    }
}

impl StagedStream {
    /// Publish the staged temporary over its target, as
    /// [`stream_and_publish_in`] ends (its metadata, fsync, the rename and
    /// the directory's fsync), only into the folder it was made in, and only
    /// while that is the folder the target's path names under `dir`: looked
    /// at before the metadata is read, and again after the fsync and after
    /// `point` is met, just before the publication, where the root that
    /// `dir` is must still be named too ([`publish_in_named_folder`]). A
    /// root or a folder moved or replaced since the body was staged (renamed
    /// aside with another put at its path, moved out of the root, removed, a
    /// file put in its place) publishes nothing and answers `Ok(false)`; the
    /// dropped temporary is removed where it is. The target's mode and extended attributes are
    /// read here, from the file the commit replaces, so a change to them
    /// while the body streamed is kept. A [`Publication::CreateOnly`] or
    /// [`Publication::CreateNew`] commit takes the name only where nothing
    /// has it and reads nothing from what is there.
    pub(crate) fn commit_in(
        self,
        dir: &cap_std::fs::Dir,
        publication: Publication,
        point: &PublishPoint<'_>,
    ) -> Result<bool> {
        self.commit_as(dir, Ending::Publish(publication), point)
    }

    /// [`commit_in`](Self::commit_in) for a replace judged before its body
    /// streamed: the temporary replaces the target only while the target is
    /// still the file `judgment` saw, unwritten, which is looked at after the
    /// temporary's fsync and after `point` is met. The mode and extended
    /// attributes it takes over are the judged file's alone, whatever holds
    /// the name while they are read ([`capture_metadata_in`]). A root or a
    /// folder no longer named answers `Ok(false)` as there; a target that is
    /// not the judged file is [`ChanError::WriteConflict`], with the
    /// temporary removed.
    pub(crate) fn commit_judged_in(
        self,
        dir: &cap_std::fs::Dir,
        judgment: FileJudgment,
        point: &PublishPoint<'_>,
    ) -> Result<bool> {
        self.commit_as(dir, Ending::Judged(judgment), point)
    }

    /// [`commit_judged_in`](Self::commit_judged_in) of `text` in place of
    /// the staged body, answering beside a failure whether the name may hold
    /// anything of it: the temporary is emptied and `text` written from its
    /// start, it takes the judged file's mode and attributes, is synced, and
    /// replaces the target only in the folder it was made in while that
    /// folder is the one the path names and the target is the judged file,
    /// unwritten. Every failure before the publication call, a target that
    /// is not the judged file included ([`ChanError::WriteConflict`]), is
    /// [`Published::No`]; the call and what follows it answer as
    /// [`publish_in_named_folder`] says, `durability` saying what is synced
    /// after the file's folder. A root or a folder no longer named answers
    /// `Ok(false)` with nothing published.
    pub(crate) fn commit_text_judged_in(
        self,
        dir: &cap_std::fs::Dir,
        judgment: FileJudgment,
        text: &[u8],
        durability: Durability,
        point: &PublishPoint<'_>,
    ) -> std::result::Result<bool, WriteFailure> {
        self.commit_reported(
            dir,
            Ending::Judged(judgment),
            Some(text),
            durability,
            point,
            false,
        )
        .map(|committed| committed.published())
        .map_err(WriteFailure::from)
    }

    /// [`commit_text_judged_in`](Self::commit_text_judged_in), answering
    /// what it published ([`StagedCommit`]) with a pin of the published
    /// file, for a caller that then proves which file its path names. The
    /// temporary is pinned after its last sync, by a second handle that
    /// reads and writes nothing, and the pin is held through the rename
    /// and every sync after it and answered with the publication
    /// ([`commit_reported`](Self::commit_reported)). The publication itself
    /// is the same in every step, failure and sync.
    pub(crate) fn commit_text_judged_numbered_in(
        self,
        dir: &cap_std::fs::Dir,
        judgment: FileJudgment,
        text: &[u8],
        durability: Durability,
        point: &PublishPoint<'_>,
    ) -> std::result::Result<StagedCommit, WriteFailure> {
        self.commit_reported(
            dir,
            Ending::Judged(judgment),
            Some(text),
            durability,
            point,
            true,
        )
        .map_err(WriteFailure::from)
    }

    /// [`commit_in`](Self::commit_in), answering what it published and,
    /// beside a failure, whether the publication call had returned success
    /// ([`commit_reported`](Self::commit_reported)): a publication that
    /// took the name carries the identity the temporary's own handle read
    /// after its last sync, before that handle closed for the publication.
    pub(crate) fn commit_in_reported(
        self,
        dir: &cap_std::fs::Dir,
        publication: Publication,
        point: &PublishPoint<'_>,
    ) -> std::result::Result<StagedCommit, PublishFailure> {
        self.commit_reported(
            dir,
            Ending::Publish(publication),
            None,
            Durability::Folder,
            point,
            false,
        )
    }

    /// The staged body from its start, at most `limit` bytes, read through
    /// the temporary's own handle by reads that name their offset, so the
    /// staged write is left as it was for its publication. A body over
    /// `limit`, found by reading one byte past it and no more, is
    /// [`ChanError::WriteTooLarge`] for text, as a text write over its
    /// budget answers, naming the body's length.
    pub(crate) fn read_body(&self, limit: u64) -> Result<Vec<u8>> {
        const CHUNK: usize = 64 * 1024;
        let file = self.tmp.as_file();
        let bound = limit.saturating_add(1);
        let mut bytes = Vec::new();
        let mut chunk = vec![0u8; CHUNK];
        loop {
            let offset = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            let room = bound.saturating_sub(offset);
            if room == 0 {
                break;
            }
            let want = usize::try_from(room).map_or(CHUNK, |room| room.min(CHUNK));
            match read_at(file, &mut chunk[..want], offset) {
                Ok(0) => break,
                Ok(read) => bytes.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(ChanError::io_with_context(error, "read tmp")),
            }
        }
        let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if read > limit {
            let size = file.metadata().map_or(read, |meta| meta.len().max(read));
            return Err(ChanError::WriteTooLarge {
                kind: AtomicWriteKind::Text.label(),
                size,
                limit,
            });
        }
        Ok(bytes)
    }

    fn commit_as(
        self,
        dir: &cap_std::fs::Dir,
        ending: Ending,
        point: &PublishPoint<'_>,
    ) -> Result<bool> {
        self.commit_reported(dir, ending, None, Durability::Folder, point, false)
            .map(|committed| committed.published())
            .map_err(|failure| WriteFailure::from(failure).error)
    }

    /// [`commit_as`](Self::commit_as), answering what it published
    /// ([`StagedCommit`]) and, beside a failure, whether the name may hold
    /// anything of the write: every failure before the publication call is
    /// [`Published::No`], and the call and what follows it answer as
    /// [`publish_in_named_folder`] says, `durability` saying what is synced
    /// after the file's folder. The temporary's identity is read from its
    /// own handle once it is synced for the last time, just before the
    /// publication closes that handle. With a `body`, the temporary
    /// is emptied and `body` written from its start before its mode and
    /// attributes are set and it is synced, so the name takes `body` in
    /// place of what was staged.
    ///
    /// A temporary synced ahead ([`sync_ahead`](Self::sync_ahead)) and not
    /// written since is compared with what is captured here: the same mode
    /// and attributes as it was given, or none given and none captured, and
    /// it is neither set nor synced again. Otherwise (others captured,
    /// changed on the replaced file since or found where none were given,
    /// or a body written here), each attribute it was given ahead that is
    /// not captured here is removed from it and read back to show it gone,
    /// then the mode and the attributes captured here are set and the
    /// temporary is synced again, so what takes the name carries the file's
    /// attributes as they are at the commit and none it lost since, and was
    /// synced after its last change. The capture is taken as read: one that
    /// found no attributes removes every attribute given ahead. Setting is
    /// best effort, as for every replace: an attribute whose set fails keeps
    /// the value it was given ahead. An attribute that cannot be shown gone
    /// publishes nothing: the temporary is removed and the answer is that
    /// error, [`Published::No`]. A temporary given a file's mode and
    /// attributes ahead publishes nothing where nothing is captured here (a
    /// create, or a replace whose name no longer holds a regular file),
    /// since it carries the mode of a file that is not being replaced: it
    /// is removed and the answer is `Ok(false)`, as for a folder no longer
    /// named. A stage a sync of whose temporary failed is spent: its commit,
    /// with a body or not, syncs nothing, meets no publish point, removes
    /// the temporary and answers [`spent_stage`], [`Published::No`].
    ///
    /// With `pinned`, the temporary is pinned once it is synced for the
    /// last time ([`AtomicWriteTemp::pin`]), before the publication closes
    /// its writable handle, and the pin is held through the publication
    /// and its syncs and answered with a publication that took the name
    /// ([`StagedCommit::Published`]): while the caller holds it, the
    /// published file's whole number is no other file's. A pin that cannot
    /// be taken fails nothing: the commit publishes as it does without one
    /// and answers no pin. Without `pinned` nothing is pinned.
    fn commit_reported(
        self,
        dir: &cap_std::fs::Dir,
        ending: Ending,
        body: Option<&[u8]>,
        durability: Durability,
        point: &PublishPoint<'_>,
        pinned: bool,
    ) -> std::result::Result<StagedCommit, PublishFailure> {
        if self.spent {
            return Err(WriteFailure::none(spent_stage()).into());
        }
        // This early look keeps the metadata from being read in a folder
        // the path does not name; the look that decides is the one after
        // the fsync, in `publish_in_named_folder`.
        let Some(named) = self.named_folder_in(dir).map_err(WriteFailure::none)? else {
            return Ok(StagedCommit::Unnamed);
        };
        let Self {
            mut tmp,
            rel,
            leaf,
            applied,
            mut synced,
            spent: _,
        } = self;
        if let Some(body) = body {
            synced = false;
            replace_content(tmp.as_file_mut(), body)
                .map_err(|e| WriteFailure::none(ChanError::io_with_context(e, "write tmp")))?;
        }
        let preserved = if ending.replaces() {
            capture_metadata_in(&named, Path::new(&leaf), ending.judgment())
        } else {
            None
        };
        if applied.is_some() && preserved.is_none() {
            drop(tmp);
            return Ok(StagedCommit::Unnamed);
        }
        if !synced || applied != preserved {
            remove_lost_xattrs_in(tmp.as_file(), applied.as_ref(), preserved.as_ref())
                .map_err(WriteFailure::none)?;
            apply_metadata_in(tmp.as_file(), &rel, preserved);
            sync_temp(tmp.as_file()).map_err(WriteFailure::none)?;
        }
        // Evidence only: a read that fails proves nothing of the file at the
        // name and fails nothing of the write.
        let written = tmp
            .as_file()
            .metadata()
            .and_then(|meta| crate::file_identity::file_of_open(tmp.as_file(), &meta))
            .ok()
            .flatten();
        let parent = tmp
            .parent()
            .try_clone()
            .map_err(|e| WriteFailure::none(map_cap_err(e, &rel)))?;
        let pin = if pinned { tmp.pin().ok() } else { None };
        let published =
            publish_in_named_folder(tmp, dir, &parent, &rel, &leaf, ending, durability, point)?;
        Ok(if published {
            StagedCommit::Published { written, pin }
        } else {
            StagedCommit::Unnamed
        })
    }
}

/// What a staged commit's publication did
/// ([`StagedStream::commit_reported`]).
pub(crate) enum StagedCommit {
    /// Nothing was published: the root or the folder the path names was no
    /// longer the one the temporary was made under, or a temporary given a
    /// file's mode ahead found no file to replace. The temporary is removed.
    Unnamed,
    /// The temporary took its file's name, and the syncs after the
    /// publication call passed. `written` is the identity the temporary's
    /// own handle read after its last sync, before the handle closed for the
    /// publication: what the name holds while nothing else took it. `None`
    /// where that read failed. `pin` holds the published file open, by the
    /// handle that pinned the temporary since before the publication closed
    /// its writable handle: while it lives the file's whole number is no
    /// other file's, so a name that answers that number holds the file this
    /// commit published. `None` for a commit that pins nothing and for a pin
    /// that could not be taken.
    Published {
        written: Option<FileId>,
        pin: Option<FilePin>,
    },
}

impl StagedCommit {
    /// Whether the temporary took its file's name.
    fn published(&self) -> bool {
        matches!(self, Self::Published { .. })
    }
}

impl StagedStream {
    /// Sync the temporary ahead of its commit, through its own handle,
    /// meeting the durability seam first, readied for the commit `ahead`
    /// names. For a create nothing is taken from what is at the name. For a
    /// replace, the mode and extended attributes are captured as that
    /// commit captures them, through the folder the temporary was made in,
    /// which is the folder the commit requires the path to name: from the
    /// regular file at the name (none where none is), or from the judged
    /// file. What is captured is set on the temporary before the sync, and
    /// the temporary carries it from then on. Where an earlier ahead sync
    /// gave the temporary attributes, each of them not captured now is
    /// removed first and read back to show it gone, as the commit does
    /// ([`commit_reported`](Self::commit_reported)); one that cannot be
    /// shown gone is the error and spends the stage. The stage remembers
    /// what it was given and, once the sync returned success, that it is
    /// synced. A sync that fails is the error and spends the stage: every
    /// later ahead sync or commit of it answers [`spent_stage`] and syncs
    /// and publishes nothing, and dropping it removes the temporary.
    pub(crate) fn sync_ahead(&mut self, ahead: Ahead<'_>) -> Result<()> {
        if self.spent {
            return Err(spent_stage());
        }
        let leaf = Path::new(&self.leaf);
        let captured = match ahead {
            Ahead::Create => None,
            Ahead::Replace => capture_metadata_in(self.tmp.parent(), leaf, None),
            Ahead::Judged(judgment) => capture_metadata_in(self.tmp.parent(), leaf, Some(judgment)),
        };
        if captured.is_some() {
            let removed =
                remove_lost_xattrs_in(self.tmp.as_file(), self.applied.as_ref(), captured.as_ref());
            if let Err(error) = removed {
                self.spent = true;
                return Err(error);
            }
            apply_metadata_in(self.tmp.as_file(), &self.rel, captured.clone());
            self.applied = captured;
        }
        if let Err(error) = sync_temp(self.tmp.as_file()) {
            self.spent = true;
            return Err(error);
        }
        self.synced = true;
        Ok(())
    }

    /// Whether the folder the temporary was made in is the folder the
    /// target's path names under `dir` now. It only looks: a folder missing
    /// at the path is not made, and answers false.
    pub(crate) fn folder_is_named_in(&self, dir: &cap_std::fs::Dir) -> Result<bool> {
        Ok(self.named_folder_in(dir)?.is_some())
    }

    /// The folder the target's path names under `dir` now, when it is the
    /// folder the temporary was made in ([`named_folder`]).
    fn named_folder_in(&self, dir: &cap_std::fs::Dir) -> Result<Option<cap_std::fs::Dir>> {
        named_folder(dir, &self.rel, self.tmp.parent())
    }
}

/// Read into `buf` from `file` at `offset`, by a read that names its offset
/// and so does not depend on the file's cursor. On Unix it moves no cursor;
/// on Windows it moves the cursor, which no caller reads by afterwards: a
/// staged write's publication never uses it, a replacing body sets it
/// before it writes ([`replace_content`]), a written file's check reads by
/// offset alone ([`WrittenFile::holds`]) and a large text's page is the
/// last read of its reader ([`crate::LargeTextReader::read_bounded_from`]).
pub(crate) fn read_at(
    file: &cap_std::fs::File,
    buf: &mut [u8],
    offset: u64,
) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use cap_std::fs::FileExt as _;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use cap_std::fs::FileExt as _;
        file.seek_read(buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, offset);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this platform has no read at an offset",
        ))
    }
}

/// Make `file` hold exactly `body`: emptied, then written from its start.
fn replace_content(file: &mut cap_std::fs::File, body: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(body)
}

/// Whether `a` and `b` are handles of one directory: one device and inode,
/// or on Windows one volume and file index.
fn same_dir(a: &cap_std::fs::Dir, b: &cap_std::fs::Dir) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        let (a, b) = (a.dir_metadata()?, b.dir_metadata()?);
        Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
    }
    #[cfg(windows)]
    {
        Ok(dir_file_id(a)? == dir_file_id(b)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        Ok(true)
    }
}

/// The volume serial number and file index of an open directory.
#[cfg(windows)]
fn dir_file_id(dir: &cap_std::fs::Dir) -> std::io::Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    // SAFETY: an all-zero `BY_HANDLE_FILE_INFORMATION` is a valid value of
    // the plain-data struct the call fills.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the borrow of `dir`, and `info` is
    // writable for the call.
    if unsafe { GetFileInformationByHandle(dir.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Map a `std::io::Error` returned by a cap-std op into our error
/// enum. cap-std rejects sandbox escapes (mid-path symlink pointing
/// outside the dir handle, absolute path passed as rel, `..` that
/// would walk above the root) with a generic io::Error, and how it
/// says so depends on who did the resolving. Where cap-std walks the
/// path itself the only signal is the message it produces ("a path
/// led outside of the filesystem"), which is fragile if cap-std
/// changes the string; a regression test pins it. On FreeBSD the
/// kernel does the resolving through `O_RESOLVE_BENEATH` and refuses
/// with `ENOTCAPABLE`, which carries no such message, so that errno
/// is matched first.
pub(crate) fn map_cap_err(err: std::io::Error, rel: &Path) -> ChanError {
    // The kernel-resolved escape, per the note above: no message to match on.
    #[cfg(target_os = "freebsd")]
    if err.raw_os_error() == Some(rustix::io::Errno::NOTCAPABLE.raw_os_error()) {
        return ChanError::SymlinkEscape(rel.to_path_buf());
    }
    let msg = err.to_string();
    if msg.contains("outside of the filesystem") || msg.contains("path escape") {
        return ChanError::SymlinkEscape(rel.to_path_buf());
    }
    ChanError::from(err)
}

/// The mode and extended attributes a replace of `leaf`, one name in `dir`,
/// takes over: those of the file `judged` judged, for a judged replace, and
/// otherwise those of the regular file at the name.
///
/// A judged replace reads the mode from the judgment's own handle (`fstat`),
/// so another file that holds the name while the metadata is captured gives
/// none of it, and a judged file this process cannot open for reading keeps
/// its mode. A plain replace reads it from a look at the name that opens
/// nothing (`lstat` through `dir`), so such a file keeps its mode too, as the
/// rename that replaces it needs no read permission; a name that is not a
/// regular file there, a symlink included, captures nothing, as an absent
/// file does.
///
/// The attributes come from a descriptor of the name opened without
/// following a final symlink and without blocking (`O_NONBLOCK`), so a FIFO
/// put at the name meanwhile cannot hold the caller, and only when that
/// descriptor is a regular file with the device and inode the mode was read
/// from: the judged file's, or the look's. An open that fails, or that finds
/// another entry, gives no attributes and keeps the mode. Platforms without
/// extended attributes capture the mode alone.
#[cfg(unix)]
fn capture_metadata_in(
    dir: &cap_std::fs::Dir,
    leaf: &Path,
    judged: Option<&FileJudgment>,
) -> Option<PreservedMeta> {
    use cap_std::fs::MetadataExt as _;
    use rustix::fs::{openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt as _;

    let (mode, node) = match judged {
        Some(judgment) => {
            let held = judgment.held_metadata().ok()?;
            (held.mode(), (held.dev(), held.ino()))
        }
        None => {
            let looked = dir.symlink_metadata(leaf).ok()?;
            if !looked.is_file() || looked.file_type().is_symlink() {
                return None;
            }
            (looked.mode(), (looked.dev(), looked.ino()))
        }
    };
    #[cfg(test)]
    capture_window::open();
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let xattrs = openat(dir, leaf, flags, Mode::empty())
        .ok()
        .map(std::fs::File::from)
        .filter(|file| {
            file.metadata().is_ok_and(|opened| {
                opened.file_type().is_file() && (opened.dev(), opened.ino()) == node
            })
        })
        .map(|file| read_xattrs_via_fd(&file, leaf))
        .unwrap_or_default();
    Some(PreservedMeta { mode, xattrs })
}

#[cfg(not(unix))]
fn capture_metadata_in(
    _dir: &cap_std::fs::Dir,
    _leaf: &Path,
    _judged: Option<&FileJudgment>,
) -> Option<PreservedMeta> {
    None
}

/// Test-only step in `capture_metadata_in` between its read of the mode and
/// the open it reads attributes through, so a test can put another entry at
/// the name after that read; the step runs once, on the thread that set it.
#[cfg(all(test, unix))]
mod capture_window {
    use std::cell::RefCell;

    type Step = Box<dyn FnOnce()>;

    thread_local! {
        static STEP: RefCell<Option<Step>> = const { RefCell::new(None) };
    }

    pub(super) fn set(step: impl FnOnce() + 'static) {
        STEP.with(|slot| *slot.borrow_mut() = Some(Box::new(step)));
    }

    pub(super) fn open() {
        if let Some(step) = STEP.with(|slot| slot.borrow_mut().take()) {
            step();
        }
    }
}

/// Test-only refusal in `remove_xattrs_via_fd`: the next removal of the
/// named attribute on the thread that set it is skipped and answers
/// `EPERM`, as a filesystem that keeps the attribute would, so a test can
/// leave on a temporary an attribute its removal cannot show gone. The test
/// that sets it runs where the test filesystem takes user attributes.
#[cfg(all(test, unix))]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) mod xattr_removal_refusal {
    use std::cell::RefCell;
    use std::ffi::{OsStr, OsString};

    thread_local! {
        static REFUSED: RefCell<Option<OsString>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(name: &str) {
        REFUSED.with(|slot| *slot.borrow_mut() = Some(name.into()));
    }

    /// Whether the removal of `name` is refused, which spends the refusal.
    pub(super) fn refuses(name: &OsStr) -> bool {
        REFUSED.with(|slot| {
            let mut slot = slot.borrow_mut();
            let refused = slot.as_deref() == Some(name);
            if refused {
                *slot = None;
            }
            refused
        })
    }
}

#[cfg(unix)]
fn apply_metadata_in(file: &cap_std::fs::File, rel: &Path, preserved: Option<PreservedMeta>) {
    use std::os::unix::fs::PermissionsExt;
    let Some(p) = preserved else { return };
    // A read-only mode would deny writes to user attributes on Linux.
    write_xattrs_via_fd(file, rel, &p.xattrs);
    let perms = cap_std::fs::Permissions::from_std(std::fs::Permissions::from_mode(p.mode));
    if let Err(e) = file.set_permissions(perms) {
        tracing::warn!(?rel, mode = %format!("{:o}", p.mode), ?e, "apply_metadata_in: chmod failed");
    }
}

#[cfg(not(unix))]
fn apply_metadata_in(_file: &cap_std::fs::File, _rel: &Path, _preserved: Option<PreservedMeta>) {}

/// Remove from a staged temporary, through its handle `file`, each extended
/// attribute `given` lists that `captured` does not: one an earlier step
/// copied from the replaced file that the file no longer has. A changed
/// attribute is in both and is left for [`apply_metadata_in`] to set, never
/// removed first. Nothing is removed where either is `None`. Each removal is
/// shown by a read back ([`remove_xattrs_via_fd`]), and one that cannot be
/// shown is the error. Callers remove before they set the mode, which may
/// take the owner's write permission and with it the right to remove a user
/// attribute, and before they sync the temporary.
#[cfg(unix)]
fn remove_lost_xattrs_in(
    file: &cap_std::fs::File,
    given: Option<&PreservedMeta>,
    captured: Option<&PreservedMeta>,
) -> Result<()> {
    let (Some(given), Some(captured)) = (given, captured) else {
        return Ok(());
    };
    // Removing an attribute needs write access and verifying it needs
    // read access. An ahead sync can take either from the temporary.
    if given.mode & 0o600 != 0o600 && given.xattrs != captured.xattrs {
        use std::os::unix::fs::PermissionsExt as _;
        let owner_rw = cap_std::fs::Permissions::from_std(std::fs::Permissions::from_mode(0o600));
        if let Err(e) = file.set_permissions(owner_rw) {
            tracing::debug!(
                ?e,
                "cannot grant owner read/write access to staged temporary for xattrs"
            );
        }
    }
    let lost: Vec<&std::ffi::OsStr> = given
        .xattrs
        .iter()
        .map(|(name, _)| name.as_os_str())
        .filter(|name| {
            !captured
                .xattrs
                .iter()
                .any(|(kept, _)| kept.as_os_str() == *name)
        })
        .collect();
    if lost.is_empty() {
        return Ok(());
    }
    remove_xattrs_via_fd(file, &lost)
}

#[cfg(not(unix))]
fn remove_lost_xattrs_in(
    _file: &cap_std::fs::File,
    _given: Option<&PreservedMeta>,
    _captured: Option<&PreservedMeta>,
) -> Result<()> {
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn read_xattrs_via_fd(file: &std::fs::File, rel: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    use xattr::FileExt;
    let names = match file.list_xattr() {
        Ok(it) => it,
        Err(e) => {
            tracing::debug!(?rel, ?e, "read_xattrs_via_fd: xattr list failed");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for name in names {
        match file.get_xattr(&name) {
            Ok(Some(v)) => out.push((name, v)),
            Ok(None) => {}
            Err(e) => tracing::debug!(?rel, ?name, ?e, "read_xattrs_via_fd: xattr get failed"),
        }
    }
    out
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn write_xattrs_via_fd(
    file: &cap_std::fs::File,
    rel: &Path,
    xattrs: &[(std::ffi::OsString, Vec<u8>)],
) {
    use xattr::FileExt;
    let file = match file.try_clone() {
        Ok(file) => file.into_std(),
        Err(error) => {
            tracing::debug!(?rel, ?error, "write_xattrs_via_fd: clone failed");
            return;
        }
    };
    for (name, value) in xattrs {
        if let Err(e) = file.set_xattr(name, value) {
            tracing::debug!(?rel, ?name, ?e, "write_xattrs_via_fd: xattr set failed");
        }
    }
}

/// Remove each attribute `names` lists from `file`, reading each back
/// through the same handle: one the read finds absent is gone, whatever the
/// removal answered, as a removal of an attribute that is not there answers
/// that it is missing. One the read still finds, or whose read fails, is
/// the error, carrying the removal's own error where it failed, and the
/// names after it are left.
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd"
))]
fn remove_xattrs_via_fd(file: &cap_std::fs::File, names: &[&std::ffi::OsStr]) -> Result<()> {
    use xattr::FileExt;
    let file = file
        .try_clone()
        .map_err(|e| ChanError::io_with_context(e, "clone tmp"))?
        .into_std();
    for name in names {
        #[cfg(test)]
        let removed = if xattr_removal_refusal::refuses(name) {
            Err(std::io::Error::from_raw_os_error(libc::EPERM))
        } else {
            file.remove_xattr(name)
        };
        #[cfg(not(test))]
        let removed = file.remove_xattr(name);
        let error = match file.get_xattr(name) {
            Ok(None) => continue,
            Ok(Some(_)) => removed
                .err()
                .unwrap_or_else(|| std::io::Error::other("still set after its removal")),
            Err(read) => read,
        };
        return Err(ChanError::io_with_context(
            error,
            format!("remove tmp xattr {}", name.to_string_lossy()),
        ));
    }
    Ok(())
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn read_xattrs_via_fd(_file: &std::fs::File, _rel: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    Vec::new()
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn remove_xattrs_via_fd(_file: &cap_std::fs::File, _names: &[&std::ffi::OsStr]) -> Result<()> {
    Ok(())
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd"
    ))
))]
fn write_xattrs_via_fd(
    _file: &cap_std::fs::File,
    _rel: &Path,
    _xattrs: &[(std::ffi::OsString, Vec<u8>)],
) {
}

/// Fsync a cap-std `Dir` so a fresh dirent inside it becomes
/// durable. Off Unix nothing is synced, and the `not(unix)` variant says
/// what its `Ok(())` does and does not tell a caller.
///
/// `O_PATH` quirk: `Dir::open_ambient_dir` opens directories with
/// `O_PATH` wherever cap-primitives has it, and `target_o_path` in
/// `cap-primitives/src/rustix/fs/dir_utils.rs` names freebsd alongside
/// linux. An `O_PATH` fd does not support `fsync`: it returns `EBADF`.
/// Dup'ing the fd preserves `O_PATH`, so a straight `try_clone_to_owned`
/// plus `sync_all` fails on both, and each needs its own way back to a
/// plain directory fd. Linux re-opens through `/proc/self/fd/<n>`. FreeBSD has
/// no procfs mounted by default, but it does accept an `O_PATH` descriptor
/// as the `dirfd` of an `*at` call, so it re-opens through
/// `openat(dir, ".")`. macOS and the remaining BSDs carry no `O_PATH` at
/// all, so the dup path is correct there.
#[cfg(target_os = "linux")]
pub(crate) fn sync_dir_handle(dir: &cap_std::fs::Dir) -> Result<()> {
    use std::os::fd::AsRawFd;
    let raw = dir.as_raw_fd();
    let proc_path = format!("/proc/self/fd/{raw}");
    let f = std::fs::File::open(&proc_path)
        .map_err(|e| ChanError::io_with_context(e, "reopen dir via procfs for fsync"))?;
    f.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync dir"))?;
    Ok(())
}

#[cfg(target_os = "freebsd")]
pub(crate) fn sync_dir_handle(dir: &cap_std::fs::Dir) -> Result<()> {
    use std::os::fd::AsFd;
    let reopened = rustix::fs::openat(
        dir.as_fd(),
        ".",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| ChanError::io_with_context(e.into(), "reopen dir for fsync"))?;
    let f: std::fs::File = reopened.into();
    f.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync dir"))?;
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "freebsd"))))]
pub(crate) fn sync_dir_handle(dir: &cap_std::fs::Dir) -> Result<()> {
    use std::os::fd::AsFd;
    let owned = dir
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| ChanError::io_with_context(e, "dup dir fd"))?;
    let f: std::fs::File = owned.into();
    f.sync_all()
        .map_err(|e| ChanError::io_with_context(e, "fsync dir"))?;
    Ok(())
}

/// Off Unix no directory is flushed: this does nothing, and its `Ok(())`
/// says only that nothing failed. A caller may not conclude from it that a
/// name made or moved in `dir` is on stable storage: the name rests on the
/// filesystem's own journaling, which this call does not force, and a
/// file's contents are flushed only where the caller syncs the file itself.
#[cfg(not(unix))]
pub(crate) fn sync_dir_handle(_dir: &cap_std::fs::Dir) -> Result<()> {
    Ok(())
}

/// Take an untrusted request path (`notes/x.md` or `../etc/passwd`)
/// and join it onto the workspace root, rejecting any traversal that
/// escapes the root. Returns the absolute joined path.
///
/// This is a LEXICAL check only: it does not detect mid-path
/// symlinks pointing outside the workspace. Use `resolve_safe_strict`
/// for that. We keep this as a fast-path for tests and for the
/// strict variant's first leg.
pub fn resolve_safe(root: &Path, requested: &str) -> Result<PathBuf> {
    let requested = requested.trim_start_matches('/');
    if requested.is_empty() {
        return Err(ChanError::PathEmpty);
    }
    let raw = Path::new(requested);
    let mut joined = PathBuf::from(root);
    for component in raw.components() {
        match component {
            Component::Normal(c) => joined.push(c),
            Component::CurDir => {}
            _ => return Err(ChanError::PathEscape),
        }
    }
    Ok(joined)
}

/// One entry in the file tree. Path is relative to the workspace root, as
/// [`rel_path_text`] spells it: `/` between components on every platform,
/// and on Unix a `\` in a name stays part of the name.
#[derive(Debug, Clone, Serialize)]
pub struct TreeEntry {
    pub path: String,
    pub is_dir: bool,
    /// Last modification time as Unix seconds. None if unavailable.
    pub mtime: Option<i64>,
    /// File size in bytes. 0 for directories.
    pub size: u64,
}

/// Hard cap on entries returned by `list_tree`. 500k covers any
/// realistic notes workspace with margin (Obsidian-shaped vaults run a
/// few thousand files; the largest in-the-wild notes corpora hit
/// low six figures). Past this we refuse to allocate the result
/// vec rather than OOM the editor; the user has either pointed
/// chan at the wrong directory (e.g. `~`) or has a cleanup job.
pub const LIST_TREE_LIMIT: usize = 500_000;

/// Hard cap on entries returned by a single-directory `list`. 50k
/// fits any directory a human could reasonably navigate; beyond
/// that the editor's tree view is unusable anyway.
pub const LIST_DIR_LIMIT: usize = 50_000;

/// Recursively list everything under `root`. Skips `.git/`, `.chan/` and
/// atomic-write temporaries at any depth. Errors with `ListingTooLarge`
/// once the walker sees more than `LIST_TREE_LIMIT` entries, so a runaway
/// or mis-pointed workspace never OOMs the caller.
pub fn list_tree(root: &Path) -> Result<Vec<TreeEntry>> {
    list_tree_cancelable(root, None)
}

/// [`list_tree`] that stops at the next walked entry once `cancel` is set,
/// returning [`ChanError::Cancelled`].
pub(crate) fn list_tree_cancelable(
    root: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    list_tree_inner(root, root, 1, None, LIST_TREE_LIMIT, cancel)
}

/// Variant of `list_tree` that also applies a caller-supplied
/// directory-name blocklist. Used by the reindex paths so a
/// `node_modules/` under the workspace doesn't force the graph
/// rebuild to walk a hundred thousand README.md files. The
/// editor's tree view keeps using the unfiltered `list_tree`.
pub fn list_tree_filtered(root: &Path, filter: &WalkFilter) -> Result<Vec<TreeEntry>> {
    list_tree_inner(root, root, 1, Some(filter), LIST_TREE_LIMIT, None)
}

/// `list_tree` variant governed by one generated scope policy.
pub fn list_tree_scoped(root: &Path, policy: &IndexScopePolicy) -> Result<Vec<TreeEntry>> {
    list_tree_scoped_cancelable(root, policy, LIST_TREE_LIMIT, None)
}

/// [`list_tree_scoped`] bounded at `limit` entries that stops at the next
/// walked entry once `cancel` is set, returning [`ChanError::Cancelled`].
pub(crate) fn list_tree_scoped_cancelable(
    root: &Path,
    policy: &IndexScopePolicy,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    list_tree_scoped_inner(root, root, 1, policy, limit, cancel)
}

/// Variant of `list_tree` scoped to the subtree at `subtree_abs`,
/// which must be `root` or a descendant. Walks only that subtree;
/// returned `TreeEntry.path` values stay relative to `root` so
/// callers see the same shape as `list_tree`.
///
/// When `subtree_abs` points at a regular file, the result is a
/// single-entry vec for that file. When it points at a directory,
/// the directory itself is included followed by its descendants
/// (matching the previous client-side filter `e.path == p ||
/// e.path.starts_with(format!("{p}/"))`). When the path doesn't
/// exist on disk, returns `Ok(vec![])` rather than an error so the
/// `list_files` tool can return an empty listing instead of a hard
/// failure when a model probes a non-existent prefix.
///
/// `LIST_TREE_LIMIT` still applies, in case a misconfigured prefix
/// covers the whole workspace (e.g. the user pointed chan at `~`).
pub fn list_tree_prefix(root: &Path, subtree_abs: &Path) -> Result<Vec<TreeEntry>> {
    list_tree_prefix_cancelable(root, subtree_abs, None)
}

/// [`list_tree_prefix`] that stops at the next walked entry once `cancel` is
/// set, returning [`ChanError::Cancelled`].
pub(crate) fn list_tree_prefix_cancelable(
    root: &Path,
    subtree_abs: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    list_tree_prefix_with_limit(root, subtree_abs, LIST_TREE_LIMIT, cancel)
}

pub(crate) fn list_tree_prefix_with_limit(
    root: &Path,
    subtree_abs: &Path,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    if !subtree_abs.exists() {
        return Ok(Vec::new());
    }
    // min_depth=0 so the prefix entry itself is included; the
    // legacy client-side filter in chan-llm did the same. Files
    // come back as their single self-entry; directories come back
    // with their own entry plus descendants.
    list_tree_inner(root, subtree_abs, 0, None, limit, cancel)
}

/// What [`list_tree_prefix_counted`] kept of a subtree, and how many of
/// the entries it walked it could not read.
#[derive(Debug, Default)]
pub(crate) struct CountedTree {
    pub(crate) entries: Vec<TreeEntry>,
    pub(crate) unread: usize,
}

/// [`list_tree_prefix_with_limit`]'s walk of the subtree at `subtree_abs`,
/// with its start (the subtree's own entry first), filter, path spelling
/// and bound, a missing subtree being empty. `cancelled` is asked with each
/// walked entry, a yes being [`ChanError::Cancelled`]. An entry the walk
/// cannot read (a walk error, an entry whose metadata fails) is skipped as
/// there and counted in [`CountedTree::unread`], so the caller can tell a
/// complete listing from one that left something out.
pub(crate) fn list_tree_prefix_counted(
    root: &Path,
    subtree_abs: &Path,
    limit: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<CountedTree> {
    if !subtree_abs.exists() {
        return Ok(CountedTree::default());
    }
    let walked = subtree_walk(subtree_abs, 0, None)
        .map(|walked| walked_entry(walked.map_err(std::io::Error::from)));
    collect_tree(root, walked, limit, cancelled, &walked_metadata)
}

/// A walked item of [`list_tree_prefix_counted`]: the item itself, except
/// that, compiled for tests and `test-hooks`, an entry of a folder whose
/// entries a test fails as entries (`walk_fault`) is a walk error.
fn walked_entry(walked: std::io::Result<DirEntry>) -> std::io::Result<DirEntry> {
    #[cfg(any(test, feature = "test-hooks"))]
    if matches!(&walked, Ok(entry)
        if walk_fault(entry) == Some(crate::rooted_fs::list_entry_faults::Fault::Entry))
    {
        return Err(std::io::Error::other("injected walk entry failure"));
    }
    walked
}

/// The metadata of an entry of [`list_tree_prefix_counted`], as the walk
/// reads it ([`entry_metadata`]), except that, compiled for tests and
/// `test-hooks`, an entry of a folder whose entries a test fails by their
/// type (`walk_fault`) has metadata that cannot be read.
fn walked_metadata(entry: &DirEntry) -> std::io::Result<Metadata> {
    #[cfg(any(test, feature = "test-hooks"))]
    if walk_fault(entry) == Some(crate::rooted_fs::list_entry_faults::Fault::Type) {
        return Err(std::io::Error::other("injected walk metadata failure"));
    }
    entry_metadata(entry)
}

/// The test fault, if any, of the folder that holds `entry`
/// ([`crate::rooted_fs::list_entry_faults`]).
#[cfg(any(test, feature = "test-hooks"))]
fn walk_fault(entry: &DirEntry) -> Option<crate::rooted_fs::list_entry_faults::Fault> {
    entry
        .path()
        .parent()
        .and_then(crate::rooted_fs::list_entry_faults::failing)
}

/// The walker of a subtree listing from `walk_from`, counted where it is
/// built (`listing_limit_test_hooks::walks_built`): no link followed, no
/// other filesystem entered, the entries [`listing_walk_keeps`] drops not
/// entered, and only folders and regular files yielded, beside the walk's
/// errors.
fn subtree_walk(
    walk_from: &Path,
    min_depth: usize,
    filter: Option<WalkFilter>,
) -> impl Iterator<Item = walkdir::Result<DirEntry>> {
    #[cfg(any(test, feature = "test-hooks"))]
    crate::workspace::listing_limit_test_hooks::record_walk_built(walk_from);
    WalkDir::new(walk_from)
        .min_depth(min_depth)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .filter_entry(move |e| listing_walk_keeps(e, filter.as_ref()))
        .filter(|walked| match walked {
            Ok(e) => {
                let ft = e.file_type();
                ft.is_dir() || ft.is_file()
            }
            Err(_) => true,
        })
}

/// Subtree listing governed by one generated scope policy.
pub fn list_tree_prefix_scoped(
    root: &Path,
    subtree_abs: &Path,
    policy: &IndexScopePolicy,
) -> Result<Vec<TreeEntry>> {
    if !subtree_abs.exists() {
        return Ok(Vec::new());
    }
    list_tree_scoped_inner(root, subtree_abs, 0, policy, LIST_TREE_LIMIT, None)
}

fn list_tree_scoped_inner(
    root: &Path,
    walk_from: &Path,
    min_depth: usize,
    policy: &IndexScopePolicy,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let iter: Box<dyn Iterator<Item = DirEntry> + '_> = if walk_from == root {
        Box::new(walk_workspace_scoped(root, policy))
    } else {
        #[cfg(any(test, feature = "test-hooks"))]
        crate::workspace::listing_limit_test_hooks::record_walk_built(walk_from);
        let walker = WalkDir::new(walk_from)
            .min_depth(min_depth)
            .follow_links(false)
            .same_file_system(true)
            .into_iter()
            .filter_entry(move |entry| {
                let Ok(rel) = entry.path().strip_prefix(policy.root()) else {
                    return false;
                };
                policy.includes(&rel_path_text(rel), entry.file_type().is_dir())
            })
            .filter_map(|result| match result {
                Ok(entry) => Some(entry),
                Err(error) => {
                    tracing::warn!("walkdir error: {error}");
                    None
                }
            })
            .filter(|entry| {
                let file_type = entry.file_type();
                file_type.is_dir() || file_type.is_file()
            });
        Box::new(walker)
    };
    tree_entries(root, iter, limit, cancel)
}

/// Collect walked entries into tree entries, refusing with
/// `ListingTooLarge` when an entry arrives after `limit` entries are collected.
/// Entries whose metadata read fails are skipped and not counted. Once
/// `cancel` is set, the next entry returns `Cancelled` instead.
fn tree_entries<'a>(
    root: &Path,
    iter: impl Iterator<Item = DirEntry> + 'a,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let cancelled = || cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed));
    collect_tree(root, iter.map(Ok), limit, &cancelled, &entry_metadata).map(|tree| tree.entries)
}

/// The metadata of a walked entry, as the walk reads it.
fn entry_metadata(entry: &DirEntry) -> std::io::Result<Metadata> {
    entry.metadata().map_err(std::io::Error::from)
}

/// [`tree_entries`] over a walk that can yield errors, with `cancelled`
/// asked with each walked entry and the entry's metadata read by
/// `metadata`: a walk error, and an entry whose metadata fails, are
/// skipped, not kept toward `limit`, and counted in
/// [`CountedTree::unread`]. The bound is checked before the metadata is
/// read, so an entry that arrives once `limit` entries are kept is refused
/// whether or not its metadata would have failed.
fn collect_tree(
    root: &Path,
    walked: impl Iterator<Item = std::io::Result<DirEntry>>,
    limit: usize,
    cancelled: &dyn Fn() -> bool,
    metadata: &dyn Fn(&DirEntry) -> std::io::Result<Metadata>,
) -> Result<CountedTree> {
    let mut tree = CountedTree::default();
    for entry in walked {
        if cancelled() {
            return Err(ChanError::Cancelled);
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!("walkdir error: {error}");
                tree.unread += 1;
                continue;
            }
        };
        if tree.entries.len() >= limit {
            return Err(ChanError::ListingTooLarge {
                observed: tree.entries.len(),
                limit,
            });
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| ChanError::PathEscape)?;
        let path_str = rel_path_text(rel);
        let meta = match metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::warn!(?path_str, ?error, "metadata failed; skipping");
                tree.unread += 1;
                continue;
            }
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64);
        tree.entries.push(TreeEntry {
            path: path_str,
            is_dir: meta.is_dir(),
            mtime,
            size: if meta.is_dir() { 0 } else { meta.len() },
        });
    }
    Ok(tree)
}

fn list_tree_inner(
    root: &Path,
    walk_from: &Path,
    min_depth: usize,
    filter: Option<&WalkFilter>,
    limit: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<TreeEntry>> {
    let iter: Box<dyn Iterator<Item = DirEntry>> = if walk_from == root {
        // Same shape the public `walk_workspace` / `walk_workspace_filtered`
        // helpers offer; reuse them so the .git / .chan, reserved-name and
        // special-file filters live in one place.
        match filter {
            Some(f) => Box::new(walk_workspace_filtered(root, f)),
            None => Box::new(walk_workspace(root)),
        }
    } else {
        // Subtree walk. Apply the same entry filter `walk_workspace`
        // applies, with `min_depth` overridden so the prefix entry
        // itself is included for callers that want to see it. When a
        // `WalkFilter` is supplied it also prunes the blocklisted dir
        // basenames at any depth, matching `walk_workspace_filtered`.
        let walker =
            subtree_walk(walk_from, min_depth, filter.cloned()).filter_map(|res| match res {
                Ok(e) => Some(e),
                Err(e) => {
                    tracing::warn!("walkdir error: {e}");
                    None
                }
            });
        Box::new(walker)
    };
    tree_entries(root, iter, limit, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Library;
    use crate::workspace::{
        semantic_write_budget, AtomicWriteKind, WorkspacePath, BINARY_STREAM_CHUNK_SIZE,
    };
    use tempfile::TempDir;

    fn workspace_fixture() -> (TempDir, TempDir, std::sync::Arc<crate::Workspace>) {
        let cfg = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let library = Library::open_at(cfg.path().join("config.toml")).unwrap();
        library.register_workspace(root.path()).unwrap();
        let workspace = library.open_workspace(root.path()).unwrap();
        (cfg, root, workspace)
    }

    #[test]
    fn classify_path_reports_directory_and_regular_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("notes")).unwrap();
        std::fs::write(tmp.path().join("notes/a.md"), "hello").unwrap();

        let dir = classify_path(tmp.path(), "notes").unwrap();
        assert_eq!(dir.kind, PathKind::Directory);
        assert_eq!(dir.permission, PathPermission::ReadWrite);
        assert_eq!(dir.link_count, 1);

        let file = classify_path(tmp.path(), "notes/a.md").unwrap();
        assert_eq!(file.kind, PathKind::RegularFile);
        assert_eq!(file.permission, PathPermission::ReadWrite);
        assert_eq!(file.link_count, 1);
        assert_eq!(file.target, None);
        assert!(!file.target_escapes_workspace);
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_read_only_permission() {
        use std::os::unix::fs::PermissionsExt;

        // Puts the directory's mode back when the test ends, pass or fail, so
        // that a user who is not root can remove the temp directory.
        struct ModeRestore(std::path::PathBuf, std::fs::Permissions);
        impl Drop for ModeRestore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, self.1.clone());
            }
        }

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("locked");
        std::fs::create_dir(&path).unwrap();
        let _restore = ModeRestore(
            path.clone(),
            std::fs::metadata(&path).unwrap().permissions(),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555)).unwrap();

        let class = classify_path(tmp.path(), "locked").unwrap();
        assert_eq!(class.kind, PathKind::Directory);
        assert_eq!(class.permission, PathPermission::ReadOnly);
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_symlink_escape() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.md"), "hello").unwrap();
        symlink("a.md", tmp.path().join("alias.md")).unwrap();
        symlink("/etc/hosts", tmp.path().join("outside.md")).unwrap();

        let inside = classify_path(tmp.path(), "alias.md").unwrap();
        assert_eq!(inside.kind, PathKind::Symlink);
        assert_eq!(inside.target.as_deref(), Some(Path::new("a.md")));
        assert!(!inside.target_escapes_workspace);

        let outside = classify_path(tmp.path(), "outside.md").unwrap();
        assert_eq!(outside.kind, PathKind::Symlink);
        assert!(outside.target_escapes_workspace);
    }

    #[test]
    fn canonicalize_failures_refuse_an_unavailable_workspace_root() {
        let parent = TempDir::new().unwrap();
        let root = parent.path().join("missing-root");
        let target = root.join("inside.md");

        assert!(matches!(
            ensure_parent_inside_root(&root, &target),
            Err(ChanError::NotFound(_))
        ));
        assert!(!target_inside_root(&root, &target));
        assert!(matches!(
            resolve_safe_strict(&root, "inside.md"),
            Err(ChanError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_failures_refuse_an_unavailable_path_parent() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        symlink("loop", root.path().join("loop")).unwrap();
        let target = root.path().join("loop/inside.md");

        assert!(matches!(
            ensure_parent_inside_root(root.path(), &target),
            Err(ChanError::Io(_))
        ));
        assert!(!target_inside_root(root.path(), &target));

        let root_canon = root.path().canonicalize().unwrap();
        assert!(matches!(
            resolve_safe_strict_canon(root.path(), &root_canon, "loop/inside.md"),
            Err(ChanError::SymlinkEscape(_))
        ));
    }

    #[test]
    fn missing_leaf_uses_its_canonical_existing_parent() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let target = root.path().join("notes/missing.md");

        ensure_parent_inside_root(root.path(), &target).unwrap();
        assert!(target_inside_root(root.path(), &target));
        assert_eq!(
            resolve_safe_strict(root.path(), "notes/missing.md").unwrap(),
            target
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_hardlink_count() {
        let tmp = TempDir::new().unwrap();
        let original = tmp.path().join("a.md");
        let twin = tmp.path().join("b.md");
        std::fs::write(&original, "hello").unwrap();
        std::fs::hard_link(&original, &twin).unwrap();

        let class = classify_path(tmp.path(), "a.md").unwrap();
        assert_eq!(class.kind, PathKind::RegularFile);
        assert!(
            class.link_count > 1,
            "expected hardlink count, got {class:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_path_reports_fifo_and_socket() {
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new().unwrap();
        let fifo = tmp.path().join("pipe");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status();
        if matches!(status, Ok(s) if s.success()) {
            let class = classify_path(tmp.path(), "pipe").unwrap();
            assert_eq!(class.kind, PathKind::Fifo);
        }

        let socket = tmp.path().join("sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let class = classify_path(tmp.path(), "sock").unwrap();
        assert_eq!(class.kind, PathKind::Socket);
    }

    #[cfg(unix)]
    #[test]
    fn classify_abs_reports_device_when_available() {
        let null = Path::new("/dev/null");
        if null.exists() {
            let class = classify_abs(Path::new("/"), null).unwrap();
            assert!(matches!(class.kind, PathKind::CharDevice | PathKind::Other));
        }
    }

    #[test]
    fn atomic_write_creates_dirs() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("a/b/c.txt");
        atomic_write(&p, b"hello").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello");
    }

    #[test]
    fn atomic_write_overwrites() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("x.txt");
        atomic_write(&p, b"v1").unwrap();
        atomic_write(&p, b"v2").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "v2");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_mode_across_overwrites() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("note.md");
        atomic_write(&p, b"v1").unwrap();
        // User chmods to 0644 (a-w for group/world is the typical
        // share setting). The next save must keep that.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write(&p, b"v2").unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "mode dropped on overwrite");
    }

    /// A staged write keeps the mode its target has when the write commits,
    /// not the mode it had when the body began: a chmod while the body
    /// streams is kept.
    #[cfg(unix)]
    #[test]
    fn a_staged_write_keeps_the_mode_its_target_has_at_the_commit() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new().unwrap();
        let path = root.path().join("note.md");
        std::fs::write(&path, "before").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let staged = stage_atomic_stream_in(
            &dir,
            Path::new("note.md"),
            AtomicWriteDestination::Replace,
            AtomicWriteKind::Text,
            1024,
            true,
            |sink| {
                sink.write_chunk(b"after ")?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                sink.write_chunk(b"the chmod")
            },
        )
        .unwrap();
        assert!(
            staged
                .commit_in(&dir, Publication::Replace, &PublishPoint::unrooted())
                .unwrap(),
            "the write commits"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (std::fs::read_to_string(&path).unwrap(), format!("{mode:o}")),
            ("after the chmod".to_string(), "600".to_string()),
            "(text, mode) after a chmod while the body streamed"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_staged_replace_keeps_user_attributes_across_read_only_mode_changes() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = workspace_fixture();
        let key = "user.chan.test";
        for (name, ahead, final_mode) in [
            ("lock.md", 0o644, 0o444),
            ("unlock.md", 0o444, 0o644),
            ("relock.md", 0o444, 0o444),
        ] {
            let path = root.path().join(name);
            std::fs::write(&path, "old").unwrap();
            let mut staged = workspace
                .stage_atomic_stream(name, AtomicWriteKind::Text, |sink| sink.write_chunk(b"new"))
                .unwrap();
            let set_mode = |mode| {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            xattr::set(&path, key, b"before").expect("the test filesystem takes user attributes");
            set_mode(ahead);
            workspace.sync_staged_replace(&mut staged).unwrap();

            set_mode(0o644);
            xattr::set(&path, key, b"after").unwrap();
            set_mode(final_mode);
            assert!(matches!(
                workspace.commit_staged(staged).unwrap(),
                Committed::Written { .. }
            ));

            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, final_mode, "{name}");
            assert_eq!(xattr::get(&path, key).unwrap().unwrap(), b"after", "{name}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_staged_replace_removes_lost_xattrs_on_read_only_and_write_only_temporaries() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = workspace_fixture();
        let key = "user.chan.gone";
        for (name, mode) in [("read.md", 0o400), ("write.md", 0o200)] {
            let path = root.path().join(name);
            std::fs::write(&path, "old").unwrap();
            let mut staged = workspace
                .stage_atomic_stream(name, AtomicWriteKind::Text, |sink| sink.write_chunk(b"new"))
                .unwrap();
            xattr::set(&path, key, b"old").expect("the test filesystem takes user attributes");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            // Let the sync copy the attribute even when it saw a write-only mode.
            capture_window::set({
                let path = path.clone();
                move || {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap()
                }
            });
            workspace.sync_staged_replace(&mut staged).unwrap();

            xattr::remove(&path, key).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
            assert!(matches!(
                workspace.commit_staged(staged).unwrap(),
                Committed::Written { .. }
            ));
            assert_eq!(std::fs::read(&path).unwrap(), b"new");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o400
            );
            assert_eq!(xattr::get(&path, key).unwrap(), None, "{name}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn atomic_write_preserves_user_xattr_on_a_read_only_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = TempDir::new().unwrap();
        let path = root.path().join("note.md");
        let key = "user.chan.test";
        std::fs::write(&path, "old").unwrap();
        xattr::set(&path, key, b"kept").expect("the test filesystem takes user attributes");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        atomic_write(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(xattr::get(&path, key).unwrap().unwrap(), b"kept");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn atomic_write_preserves_user_xattr_across_overwrites() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("note.md");
        atomic_write(&p, b"v1").unwrap();
        // user.* is the unprivileged xattr namespace on Linux and a
        // valid attr on macOS HFS+/APFS. We test against it because
        // it doesn't require any privilege and is supported on the
        // target's standard test filesystem.
        let key = "user.chan.test";
        if let Err(_e) = xattr::set(&p, key, b"hello") {
            // tmpfs / sandboxed CI may reject user.* xattrs; skip.
            return;
        }
        atomic_write(&p, b"v2").unwrap();
        let got = xattr::get(&p, key).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(&b"hello"[..]),
            "xattr lost on overwrite"
        );
    }

    /// A replace keeps the mode of a file this process cannot open for
    /// reading: the rename that replaces it needs no read permission, and
    /// the mode comes from a look at the name. Staged through a workspace
    /// and streamed in one call through a standalone root alike.
    #[cfg(unix)]
    #[test]
    fn a_replace_keeps_the_mode_of_a_file_this_process_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_cfg, root, workspace) = workspace_fixture();
        let mini = crate::MiniWorkspace::open(root.path(), root.path(), 1 << 20).unwrap();
        let mut answers = Vec::new();
        for (name, staged) in [("staged.bin", true), ("streamed.bin", false)] {
            let path = root.path().join(name);
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
            if std::fs::File::open(&path).is_ok() {
                // A process that reads a mode 0200 file (root) cannot show
                // what this pins.
                eprintln!("skipped: this process can read a mode 0200 file");
                return;
            }
            let written = if staged {
                let body = workspace
                    .stage_atomic_stream(name, AtomicWriteKind::Bytes, |sink| {
                        sink.write_chunk(b"new")
                    })
                    .unwrap();
                // The published file has the kept mode, which this process
                // cannot open to read, so the look after the publication
                // reads the name's metadata and holds no handle.
                matches!(
                    workspace.commit_staged(body),
                    Ok(Committed::Written { held: None, .. })
                )
            } else {
                mini.write_atomic_stream(name, AtomicWriteKind::Bytes, |sink| {
                    sink.write_chunk(b"new")
                })
                .is_ok()
            };
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            answers.push((
                name,
                written,
                format!("{mode:o}"),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
        assert_eq!(
            answers,
            [
                ("staged.bin", true, "200".to_string(), "new".to_string()),
                ("streamed.bin", true, "200".to_string(), "new".to_string()),
            ],
            "(the file, written, its mode after the replace, its text)"
        );
    }

    /// The attributes a replace takes over come only from the file the
    /// capture's look saw: another regular file renamed onto the name after
    /// that look gives none of its attributes, and the looked-at mode is
    /// kept.
    #[cfg(target_os = "linux")]
    #[test]
    fn metadata_capture_takes_no_attribute_from_a_file_swapped_in_after_its_look() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = TempDir::new().unwrap();
        let path = root.path().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        capture_window::set({
            let (swapped, path) = (std::rc::Rc::clone(&swapped), path.clone());
            move || {
                let other = path.with_file_name("other.txt");
                std::fs::write(&other, "theirs").unwrap();
                std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o604)).unwrap();
                xattr::set(&other, "user.chan.theirs", b"theirs")
                    .expect("the test filesystem takes user attributes");
                std::fs::rename(&other, &path).unwrap();
                swapped.set(true);
            }
        });

        let captured = capture_metadata_in(&dir, Path::new("a.txt"), None)
            .map(|meta| (format!("{:o}", meta.mode & 0o777), meta.xattrs));

        assert_eq!(
            (swapped.get(), captured),
            (true, Some(("640".to_string(), Vec::new()))),
            "(the file was swapped in, the mode and attributes captured)"
        );
    }

    /// The mode and extended attributes a replace takes over: a regular
    /// file gives both, and a FIFO put at the name after the look is never
    /// waited on, so the capture keeps the looked-at mode and no attributes.
    #[cfg(unix)]
    #[test]
    fn metadata_capture_reads_a_regular_file_and_never_blocks_on_a_fifo_swapped_in() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let root = TempDir::new().unwrap();
        let path = root.path().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let xattr_set = xattr::set(&path, "user.chan.test", b"kept").is_ok();
        let regular =
            capture_metadata_in(&dir, Path::new("a.txt"), None).expect("a regular file's metadata");
        assert_eq!(format!("{:o}", regular.mode & 0o777), "640");
        // tmpfs or a sandbox may refuse user.* attributes; the mode still
        // shows the capture read the file.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if xattr_set {
            assert!(
                regular
                    .xattrs
                    .iter()
                    .any(|(name, value)| name == "user.chan.test" && value == b"kept"),
                "the attribute was not captured"
            );
        }

        let swapped = Arc::new(AtomicBool::new(false));
        let (sent, captured) = std::sync::mpsc::channel();
        std::thread::spawn({
            let (path, swapped) = (path.clone(), Arc::clone(&swapped));
            move || {
                capture_window::set(move || {
                    std::fs::remove_file(&path).expect("remove the file");
                    let status = std::process::Command::new("mkfifo")
                        .arg(&path)
                        .status()
                        .expect("mkfifo");
                    assert!(status.success(), "mkfifo: {status}");
                    swapped.store(true, Ordering::SeqCst);
                });
                let _ = sent.send(
                    capture_metadata_in(&dir, Path::new("a.txt"), None)
                        .map(|meta| (format!("{:o}", meta.mode & 0o777), meta.xattrs.len())),
                );
            }
        });
        match captured.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(captured) => assert_eq!(
                (swapped.load(Ordering::SeqCst), captured),
                (true, Some(("640".to_string(), 0))),
                "(the FIFO was swapped in, the mode and the number of attributes captured)"
            ),
            Err(_) => {
                // Release the open the capture is blocked in, so its thread
                // ends.
                let _release = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path);
                panic!("capturing metadata blocked on a FIFO swapped in before its open");
            }
        }
    }

    /// A judged replace takes its mode and extended attributes only from
    /// the file it judged: another file (another mode, another attribute)
    /// that holds the name when the commit captures the metadata gives
    /// neither, though the judged file is back at the name for the commit's
    /// last look and the replace lands. The judged file comes back at the
    /// capture's open, which then reads the judged file's attributes, or at
    /// the publish point, after the capture, which then takes none.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_judged_replace_takes_its_mode_and_attributes_only_from_the_judged_file() {
        use std::cell::Cell;
        use std::os::unix::fs::PermissionsExt as _;
        use std::rc::Rc;

        let mode = |path: &Path| {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            format!("{mode:o}")
        };
        let attributes = |path: &Path| {
            let mut names: Vec<String> = xattr::list(path)
                .unwrap()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| name.starts_with("user.chan."))
                .collect();
            names.sort();
            names
        };
        let mut answers = Vec::new();
        let mut expected = Vec::new();
        for back_at_capture in [true, false] {
            let root = TempDir::new().unwrap();
            let path = root.path().join("a.txt");
            let (judged_aside, other_aside) = (
                root.path().join("judged.aside"),
                root.path().join("other.aside"),
            );
            std::fs::write(&path, "judged").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            let with_attributes = xattr::set(&path, "user.chan.judged", b"judged").is_ok();
            if !with_attributes {
                eprintln!(
                    "skipped the attribute half: the test directory takes no user.* attribute"
                );
            }
            let dir = cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority())
                .unwrap();
            let judgment =
                crate::file_identity::judge(&dir, std::ffi::OsStr::new("a.txt")).unwrap();
            let staged = stage_atomic_stream_in(
                &dir,
                Path::new("a.txt"),
                AtomicWriteDestination::Replace,
                AtomicWriteKind::Bytes,
                1024,
                false,
                |sink| sink.write_chunk(b"mine"),
            )
            .unwrap();
            // Another file holds the name once the body is staged.
            std::fs::rename(&path, &judged_aside).unwrap();
            let other = root.path().join("other.txt");
            std::fs::write(&other, "other").unwrap();
            std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o604)).unwrap();
            if with_attributes {
                xattr::set(&other, "user.chan.other", b"other").unwrap();
            }
            std::fs::rename(&other, &path).unwrap();
            let put_back = {
                let (path, judged_aside, other_aside) =
                    (path.clone(), judged_aside.clone(), other_aside.clone());
                move || {
                    std::fs::rename(&path, &other_aside).unwrap();
                    std::fs::rename(&judged_aside, &path).unwrap();
                }
            };
            let (at_capture, at_publish) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
            let point = PublishPoint {
                step: Box::new({
                    let (at_publish, put_back) = (Rc::clone(&at_publish), put_back.clone());
                    move || {
                        at_publish.set(true);
                        if !back_at_capture {
                            put_back();
                        }
                    }
                }),
                ..PublishPoint::unrooted()
            };
            capture_window::set({
                let at_capture = Rc::clone(&at_capture);
                move || {
                    at_capture.set(true);
                    if back_at_capture {
                        put_back();
                    }
                }
            });

            let committed = staged.commit_judged_in(&dir, judgment, &point);

            answers.push((
                back_at_capture,
                at_capture.get(),
                at_publish.get(),
                committed.map_err(|error| error.to_string()),
                std::fs::read_to_string(&path).unwrap(),
                mode(&path),
                attributes(&path),
            ));
            expected.push((
                back_at_capture,
                true,
                true,
                Ok(true),
                "mine".to_string(),
                "640".to_string(),
                if with_attributes && back_at_capture {
                    vec!["user.chan.judged".to_string()]
                } else {
                    Vec::new()
                },
            ));
        }
        assert_eq!(
            answers, expected,
            "(the judged file back at the capture's open, the capture step ran, the publish \
             step ran, published, the text, the mode and the user attributes of the file)"
        );
    }

    /// A judged replace keeps the mode of a judged file this process cannot
    /// open for reading: the judgment opens it for its identity alone, and
    /// the mode is read from that handle.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_judged_replace_keeps_the_mode_of_a_judged_file_this_process_cannot_read() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = TempDir::new().unwrap();
        let path = root.path().join("a.bin");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
        if std::fs::File::open(&path).is_ok() {
            // A process that reads a mode 0200 file (root) cannot show what
            // this pins.
            eprintln!("skipped: this process can read a mode 0200 file");
            return;
        }
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let judgment = crate::file_identity::judge(&dir, std::ffi::OsStr::new("a.bin")).unwrap();
        let staged = stage_atomic_stream_in(
            &dir,
            Path::new("a.bin"),
            AtomicWriteDestination::Replace,
            AtomicWriteKind::Bytes,
            1024,
            false,
            |sink| sink.write_chunk(b"new"),
        )
        .unwrap();

        let committed = staged
            .commit_judged_in(&dir, judgment, &PublishPoint::unrooted())
            .map_err(|error| error.to_string());

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            (
                committed,
                format!("{mode:o}"),
                std::fs::read_to_string(&path).unwrap()
            ),
            (Ok(true), "200".to_string(), "new".to_string()),
            "(published, the mode after the judged replace, the text)"
        );
    }

    #[test]
    fn atomic_write_failure_leaves_no_temporaries() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let target = dir.join("out");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep"), b"kept").unwrap();
        // Renaming a file over a non-empty directory fails on every
        // platform, after the temporary is written and synced.
        let result = atomic_write(&target, b"unpublished");
        assert!(
            result.is_err(),
            "write over a directory unexpectedly published"
        );
        assert_eq!(
            std::fs::read(target.join("keep")).unwrap(),
            b"kept",
            "failed write disturbed the directory's content"
        );
        assert!(
            std::fs::read_dir(dir)
                .unwrap()
                .all(|entry| !is_atomic_write_temp_name(
                    entry.unwrap().file_name().to_str().unwrap_or("")
                )),
            "temporary left behind after failed write"
        );
    }

    /// A reader holding the old file open keeps the old bytes while a fresh
    /// open sees the replacement. The open handle shares delete access, so
    /// the rename replaces the target instead of failing on it.
    #[test]
    fn atomic_write_replaces_a_file_open_by_another_handle() {
        use std::io::Read;

        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("shared.bin");
        std::fs::write(&target, b"old-bytes").unwrap();
        let mut reader = std::fs::File::open(&target).unwrap();
        atomic_write(&target, b"new-bytes").unwrap();
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old-bytes", "open reader did not keep the old bytes");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"new-bytes",
            "fresh open did not see the replacement"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TEMPORARY;
            let attributes = std::fs::metadata(&target)
                .expect("stat published file")
                .file_attributes();
            assert_eq!(
                attributes & FILE_ATTRIBUTE_TEMPORARY,
                0,
                "published file kept the temporary attribute"
            );
        }
    }

    #[test]
    fn tree_entries_refuses_with_the_callers_limit() {
        let root = TempDir::new().unwrap();
        for name in ["a.md", "b.md", "c.md"] {
            std::fs::write(root.path().join(name), "x").unwrap();
        }
        let walk = || {
            WalkDir::new(root.path())
                .min_depth(1)
                .into_iter()
                .filter_map(|entry| entry.ok())
        };
        // The bound is the caller's, not `LIST_TREE_LIMIT`.
        let error = tree_entries(root.path(), walk(), 2, None).unwrap_err();
        assert!(
            matches!(
                error,
                ChanError::ListingTooLarge {
                    observed: 2,
                    limit: 2
                }
            ),
            "{error:?}"
        );
        assert_eq!(tree_entries(root.path(), walk(), 3, None).unwrap().len(), 3);
    }

    #[test]
    fn a_cancel_during_the_walk_stops_it_at_the_next_entry() {
        let root = TempDir::new().unwrap();
        for name in ["a.md", "b.md", "c.md", "d.md"] {
            std::fs::write(root.path().join(name), "x").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut yielded = 0;
        let walk = WalkDir::new(root.path())
            .min_depth(1)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .inspect(|_| {
                yielded += 1;
                if yielded == 2 {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            });
        let result = tree_entries(root.path(), walk, LIST_TREE_LIMIT, Some(&cancel));
        assert!(
            matches!(result, Err(ChanError::Cancelled)),
            "a cancelled walk returned {:?}",
            result.as_ref().map(Vec::len)
        );
        assert_eq!(yielded, 2, "the walk read past the cancel");
    }

    #[test]
    fn list_tree_skips_internal_dirs() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".chan")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".git/objects")).unwrap();
        std::fs::write(tmp.path().join(".chan/x"), b"").unwrap();
        std::fs::write(tmp.path().join(".git/HEAD"), b"").unwrap();
        std::fs::write(tmp.path().join("note.md"), b"hi").unwrap();
        let tree = list_tree(tmp.path()).unwrap();
        let paths: Vec<_> = tree.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"note.md"));
        assert!(!paths.iter().any(|p| p.starts_with(".chan")));
        assert!(!paths.iter().any(|p| p.starts_with(".git")));
    }

    #[test]
    fn list_tree_prefix_walks_only_subtree() {
        let tmp = TempDir::new().unwrap();
        // Layout:
        //   notes/
        //     a.md
        //     deep/b.md
        //   other/c.md
        //   top.md
        std::fs::create_dir_all(tmp.path().join("notes/deep")).unwrap();
        std::fs::create_dir_all(tmp.path().join("other")).unwrap();
        std::fs::write(tmp.path().join("notes/a.md"), b"a").unwrap();
        std::fs::write(tmp.path().join("notes/deep/b.md"), b"b").unwrap();
        std::fs::write(tmp.path().join("other/c.md"), b"c").unwrap();
        std::fs::write(tmp.path().join("top.md"), b"t").unwrap();

        let entries = list_tree_prefix(tmp.path(), &tmp.path().join("notes")).unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();
        // The prefix entry itself is included (matches the legacy
        // client-side filter), plus everything under it.
        assert!(paths.contains(&"notes"), "got {paths:?}");
        assert!(paths.contains(&"notes/a.md"));
        assert!(paths.contains(&"notes/deep"));
        assert!(paths.contains(&"notes/deep/b.md"));
        // Nothing outside the subtree leaks in.
        assert!(!paths.iter().any(|p| p.starts_with("other")));
        assert!(!paths.contains(&"top.md"));
    }

    #[test]
    fn list_tree_prefix_returns_single_entry_for_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("note.md"), b"hi").unwrap();
        let entries = list_tree_prefix(tmp.path(), &tmp.path().join("note.md")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "note.md");
        assert!(!entries[0].is_dir);
    }

    #[test]
    fn list_tree_prefix_missing_path_returns_empty() {
        let tmp = TempDir::new().unwrap();
        // The model passes a nonexistent prefix (typo, stale path);
        // we want an empty listing rather than a hard error.
        let entries = list_tree_prefix(tmp.path(), &tmp.path().join("nope")).unwrap();
        assert!(entries.is_empty());
    }

    /// The recursive listing walks, taken while a streamed write holds its
    /// temporary on disk and a create holds its stage directory, leave both
    /// reserved names out at every depth, as the one-level listing does. A
    /// subtree walk asked for a reserved name answers empty, as it does for
    /// `.git`. Other dot names stay listed.
    #[test]
    fn recursive_listing_walks_omit_atomic_write_temporaries() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::create_dir_all(root.path().join("sub/deep")).unwrap();
        for name in [".chan-note", "sub/.hidden", "sub/deep/a.md"] {
            std::fs::write(root.path().join(name), "user").unwrap();
        }
        let sub = cap_std::fs::Dir::open_ambient_dir(
            root.path().join("sub"),
            cap_std::ambient_authority(),
        )
        .unwrap();
        let stage = AtomicWriteStage::new(&sub).unwrap();
        stage.dir().write("payload", b"staged").unwrap();
        let filter = WalkFilter::new([] as [&str; 0]);
        let rel = |entry: DirEntry| rel_path_text(entry.path().strip_prefix(root.path()).unwrap());
        let paths = |tree: Vec<TreeEntry>| -> Vec<String> {
            tree.into_iter().map(|entry| entry.path).collect()
        };
        workspace
            .write_atomic_stream("sub/deep/upload.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                let reserved: Vec<String> = WalkDir::new(root.path())
                    .into_iter()
                    .map(|entry| entry.unwrap())
                    .filter(|entry| is_atomic_write_temp_name(&entry.file_name().to_string_lossy()))
                    .map(rel)
                    .collect();
                assert_eq!(
                    reserved.len(),
                    2,
                    "a temporary and a stage on disk: {reserved:?}"
                );
                for (walk, listed) in [
                    ("list_tree", paths(list_tree(root.path()).unwrap())),
                    (
                        "list_tree_filtered",
                        paths(list_tree_filtered(root.path(), &filter).unwrap()),
                    ),
                    (
                        "list_tree_prefix",
                        paths(list_tree_prefix(root.path(), &root.path().join("sub")).unwrap()),
                    ),
                    (
                        "walk_workspace",
                        walk_workspace(root.path()).map(rel).collect(),
                    ),
                ] {
                    assert!(
                        !listed
                            .iter()
                            .any(|path| path.split('/').any(is_atomic_write_temp_name)),
                        "{walk} lists a reserved name: {listed:?}"
                    );
                    for name in ["sub/.hidden", "sub/deep/a.md"] {
                        assert!(listed.iter().any(|path| path == name), "{walk}: {listed:?}");
                    }
                }
                for name in &reserved {
                    assert_eq!(
                        paths(list_tree_prefix(root.path(), &root.path().join(name)).unwrap()),
                        Vec::<String>::new(),
                        "{name}"
                    );
                }
                Ok(())
            })
            .unwrap();
        drop(stage);
        assert!(paths(list_tree(root.path()).unwrap()).contains(&"sub/deep/upload.bin".to_string()));
    }

    /// The trash's hidden name is in the reserved namespace by its prefix
    /// alone, case-sensitively; a name beside it stays ordinary.
    #[test]
    fn reserved_namespace_holds_the_trash_hidden_name() {
        for name in [
            ".chan-trash-del-",
            ".chan-trash-del-1766534400000000000",
            ".chan-trash-del-1766534400000000000-1",
        ] {
            assert!(is_atomic_write_temp_name(name), "reserved {name}");
        }
        for name in [
            ".chan-trash-delx",
            ".chan-trash-del",
            "chan-trash-del-1",
            ".CHAN-TRASH-DEL-1",
            "a.chan-trash-del-1",
            ".chan-trash-",
        ] {
            assert!(!is_atomic_write_temp_name(name), "ordinary {name}");
        }
    }

    /// A folder with the trash's hidden name, everything in it, and a file
    /// with that name are left out of every recursive listing walk at any
    /// depth; a subtree walk asked for the folder answers empty. Names
    /// beside the prefix stay listed.
    #[test]
    fn recursive_listing_walks_omit_the_trash_hidden_name() {
        let root = TempDir::new().unwrap();
        for name in [
            ".chan-trash-del-1/inner.md",
            "sub/.chan-trash-del-2/deeper/x.md",
            "sub/deep/.chan-trash-del-3",
            "sub/deep/a.md",
            ".chan-trash-delx/y.md",
            "chan-trash-del-1",
        ] {
            let path = root.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "user").unwrap();
        }
        let filter = WalkFilter::new([] as [&str; 0]);
        let policy = IndexScopePolicy::new(
            root.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new([] as [&str; 0]),
        )
        .unwrap();
        let rel = |entry: DirEntry| rel_path_text(entry.path().strip_prefix(root.path()).unwrap());
        let paths = |tree: Vec<TreeEntry>| -> Vec<String> {
            tree.into_iter().map(|entry| entry.path).collect()
        };
        for (walk, listed) in [
            ("list_tree", paths(list_tree(root.path()).unwrap())),
            (
                "list_tree_filtered",
                paths(list_tree_filtered(root.path(), &filter).unwrap()),
            ),
            (
                "list_tree_prefix",
                paths(list_tree_prefix(root.path(), &root.path().join("sub")).unwrap()),
            ),
            (
                "walk_workspace",
                walk_workspace(root.path()).map(rel).collect(),
            ),
            (
                "walk_workspace_scoped",
                walk_workspace_scoped(root.path(), &policy)
                    .map(rel)
                    .collect(),
            ),
        ] {
            assert!(
                !listed.iter().any(|path| path
                    .split('/')
                    .any(|part| part.starts_with(".chan-trash-del-"))),
                "{walk} lists the hidden name: {listed:?}"
            );
            assert!(
                listed.iter().any(|path| path == "sub/deep/a.md"),
                "{walk}: {listed:?}"
            );
            if walk != "list_tree_prefix" {
                for name in [".chan-trash-delx/y.md", "chan-trash-del-1"] {
                    assert!(listed.iter().any(|path| path == name), "{walk}: {listed:?}");
                }
            }
        }
        for name in [".chan-trash-del-1", "sub/.chan-trash-del-2"] {
            assert_eq!(
                paths(list_tree_prefix(root.path(), &root.path().join(name)).unwrap()),
                Vec::<String>::new(),
                "{name}"
            );
        }
    }

    /// The index scope excludes the trash's hidden name, as a folder, as a
    /// file and below a folder, by hard exclusion that no ignore-file
    /// negation reopens; names beside the prefix stay in scope.
    #[test]
    fn the_trash_hidden_name_is_hard_excluded_from_the_index_scope() {
        let root = TempDir::new().unwrap();
        std::fs::write(
            root.path().join(".gitignore"),
            "!.chan-trash-del-*/\n!.chan-trash-del-*\n!*.md\n",
        )
        .unwrap();
        let policy = IndexScopePolicy::new(
            root.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new([] as [&str; 0]),
        )
        .unwrap();
        for (name, is_dir) in [
            (".chan-trash-del-1", true),
            (".chan-trash-del-1/keep.md", false),
            ("nested/.chan-trash-del-2/keep.md", false),
            ("nested/.chan-trash-del-3", false),
        ] {
            assert_eq!(
                policy.decision(name, is_dir),
                IndexScopeDecision::Exclude(IndexScopeExclusion::Hard),
                "{name}"
            );
        }
        for (name, is_dir) in [
            (".chan-trash-delx", true),
            (".chan-trash-delx/keep.md", false),
            ("chan-trash-del-1/keep.md", false),
        ] {
            assert_eq!(
                policy.decision(name, is_dir),
                IndexScopeDecision::Include,
                "{name}"
            );
        }
    }

    #[test]
    fn resolve_safe_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        assert!(matches!(
            resolve_safe(tmp.path(), "../escape").unwrap_err(),
            ChanError::PathEscape
        ));
        assert!(matches!(
            resolve_safe(tmp.path(), "a/../b").unwrap_err(),
            ChanError::PathEscape
        ));
    }

    #[test]
    fn validate_rel_rejects_nul_in_any_component() {
        for path in ["\0marked.md", "notes/\0marked.md", "notes/marked\0.md"] {
            assert!(matches!(validate_rel(path), Err(ChanError::PathEscape)));
        }
    }

    #[test]
    fn resolve_safe_accepts_normal() {
        let tmp = TempDir::new().unwrap();
        let r = resolve_safe(tmp.path(), "notes/x.md").unwrap();
        assert!(r.starts_with(tmp.path()));
        assert!(r.ends_with("notes/x.md"));
    }

    #[test]
    fn is_editable_text_covers_markdown_and_text() {
        // Markdown-class.
        assert!(is_editable_text("note.md"));
        assert!(is_editable_text("a/b/c.txt"));
        assert!(is_editable_text("README.MD"));
        // Text-class (source / config / shell / well-known
        // basenames). All editable through the UTF-8 gate.
        assert!(is_editable_text("src/main.py"));
        assert!(is_editable_text("Cargo.toml"));
        assert!(is_editable_text("config.yaml"));
        assert!(is_editable_text("script.sh"));
        assert!(is_editable_text(".gitignore"));
        assert!(is_editable_text("Makefile"));
        assert!(is_editable_text("Dockerfile"));
        assert!(is_editable_text("LICENSE"));
        // Non-textual.
        assert!(!is_editable_text("image.png"));
        assert!(!is_editable_text("doc.pdf"));
        assert!(!is_editable_text("archive.zip"));
        assert!(!is_editable_text("song.mp3"));
        assert!(!is_editable_text(""));
    }

    #[test]
    fn is_indexable_text_stays_markdown_only() {
        // Markdown-class is indexable + graph-parsed.
        assert!(is_indexable_text("note.md"));
        assert!(is_indexable_text("a/b/c.txt"));
        assert!(is_indexable_text("README.MD"));
        // Text-class is editable but **not** indexed: avoids
        // `#include` looking like a `#tag` and similar false
        // positives.
        assert!(!is_indexable_text("src/main.py"));
        assert!(!is_indexable_text("Cargo.toml"));
        assert!(!is_indexable_text("Makefile"));
        // Everything else stays excluded.
        assert!(!is_indexable_text("image.png"));
        assert!(!is_indexable_text("doc.pdf"));
        assert!(!is_indexable_text("song.mp3"));
        assert!(!is_indexable_text(""));
    }

    #[test]
    fn is_markdown_file_excludes_plain_text() {
        assert!(is_markdown_file("note.md"));
        assert!(is_markdown_file("README.MD"));
        assert!(!is_markdown_file("notes/notes.txt"));
        assert!(!is_markdown_file("src/main.py"));
        assert!(!is_markdown_file("Cargo.toml"));
        assert!(!is_markdown_file("Makefile"));
        assert!(!is_markdown_file(""));
    }

    #[test]
    fn classify_covers_each_class() {
        // EditableText (markdown-class).
        assert_eq!(classify("note.md"), FileClass::EditableText);
        assert_eq!(classify("a/b/c.txt"), FileClass::EditableText);
        assert_eq!(classify("README.MD"), FileClass::EditableText);
        // Image.
        assert_eq!(classify("img.png"), FileClass::Image);
        assert_eq!(classify("photo.JPG"), FileClass::Image);
        assert_eq!(classify("icon.svg"), FileClass::Image);
        assert_eq!(classify("anim.gif"), FileClass::Image);
        assert_eq!(classify("modern.webp"), FileClass::Image);
        assert_eq!(classify("new.avif"), FileClass::Image);
        // Pdf.
        assert_eq!(classify("doc.pdf"), FileClass::Pdf);
        assert_eq!(classify("paper.PDF"), FileClass::Pdf);
        // Text: source code.
        assert_eq!(classify("script.sh"), FileClass::Text);
        assert_eq!(classify("main.py"), FileClass::Text);
        assert_eq!(classify("lib.rs"), FileClass::Text);
        assert_eq!(classify("App.tsx"), FileClass::Text);
        assert_eq!(classify("server.go"), FileClass::Text);
        // Text: config + data.
        assert_eq!(classify("Cargo.toml"), FileClass::Text);
        assert_eq!(classify("config.yaml"), FileClass::Text);
        assert_eq!(classify("package.json"), FileClass::Text);
        assert_eq!(classify("data.csv"), FileClass::Text);
        assert_eq!(classify("schema.sql"), FileClass::Text);
        // Whiteboard scene: Text so the write gate accepts CREATING a new
        // board (an unknown extension with nothing on disk to sniff would
        // otherwise be refused).
        assert_eq!(classify("board.excalidraw"), FileClass::Text);
        // Text: web / markup.
        assert_eq!(classify("index.html"), FileClass::Text);
        assert_eq!(classify("style.css"), FileClass::Text);
        assert_eq!(classify("readme.rst"), FileClass::Text);
        // Text: well-known basenames (no ext or all-caps).
        assert_eq!(classify("Makefile"), FileClass::Text);
        assert_eq!(classify("notes/Dockerfile"), FileClass::Text);
        assert_eq!(classify("LICENSE"), FileClass::Text);
        assert_eq!(classify("CHANGELOG"), FileClass::Text);
        // Text: dotfiles.
        assert_eq!(classify(".gitignore"), FileClass::Text);
        assert_eq!(classify(".editorconfig"), FileClass::Text);
        // Other: opaque binaries and unknowns.
        assert_eq!(classify("archive.zip"), FileClass::Other);
        assert_eq!(classify("song.mp3"), FileClass::Other);
        assert_eq!(classify("font.ttf"), FileClass::Other);
        assert_eq!(classify(""), FileClass::Other);
        // Case insensitivity for known textual extensions.
        assert_eq!(classify("Main.PY"), FileClass::Text);
        assert_eq!(classify("Build.YAML"), FileClass::Text);
    }

    #[test]
    fn classify_reads_schema_and_hardware_sources_as_text_and_bmp_as_image() {
        // The frontend's path classifier mirrors these arms and
        // `make file-classes-check` holds the two together.
        for ext in [
            "cs", "d", "edn", "f", "f90", "f95", "gql", "graphql", "jl", "jsonc", "odin", "proto",
            "s", "sv", "v", "verilog", "vhd", "vhdl",
        ] {
            assert_eq!(classify(&format!("a.{ext}")), FileClass::Text, "a.{ext}");
        }
        assert_eq!(classify("a.cs"), FileClass::Text);
        assert_eq!(classify("a.proto"), FileClass::Text);
        assert_eq!(classify("a.bmp"), FileClass::Image);
        assert_eq!(classify("Scan.BMP"), FileClass::Image);
    }

    #[test]
    fn looks_like_text_accepts_real_text() {
        assert!(looks_like_text(b""));
        assert!(looks_like_text(b"plain ascii\n"));
        assert!(looks_like_text(
            "alias gs='git status'\nexport EDITOR=vim\n".as_bytes()
        ));
        // Multibyte UTF-8 well inside the sample.
        assert!(looks_like_text(
            "caf\u{e9} \u{1f600} \u{4e2d}\u{6587}".as_bytes()
        ));
    }

    #[test]
    fn looks_like_text_rejects_binary() {
        // A NUL byte is the canonical binary marker.
        assert!(!looks_like_text(b"text then\x00binary"));
        // A PNG header: NUL bytes + non-UTF-8.
        assert!(!looks_like_text(&[
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a
        ]));
        // A lone continuation byte is invalid UTF-8 (error_len = Some).
        assert!(!looks_like_text(&[0x80]));
        // Latin-1 bytes that aren't valid UTF-8.
        assert!(!looks_like_text(&[b'a', 0xe9, b'b']));
    }

    #[test]
    fn looks_like_text_tolerates_truncated_trailing_multibyte() {
        // A 3-byte CJK char cut after its first byte at the sample
        // boundary: valid up to the cut, no NUL -> still text.
        let full = "\u{4e2d}".as_bytes(); // 3 bytes
        assert!(looks_like_text(&full[..1]));
        // But a NUL anywhere still wins over the truncation grace.
        assert!(!looks_like_text(&[full[0], 0x00]));
    }

    #[test]
    fn sniff_image_mime_matches_known_signatures() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a..."), Some("image/gif"));
        assert_eq!(sniff_image_mime(b"GIF87a..."), Some("image/gif"));
        // WEBP is RIFF....WEBP: the size word between the two tags varies.
        assert_eq!(
            sniff_image_mime(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
    }

    #[test]
    fn sniff_image_mime_rejects_non_images() {
        assert_eq!(sniff_image_mime(b""), None);
        assert_eq!(sniff_image_mime(b"plain text"), None);
        // A truncated or wrong RIFF (no WEBP tag) is not an image.
        assert_eq!(sniff_image_mime(b"RIFF\x24\x00\x00\x00WAVE"), None);
        assert_eq!(sniff_image_mime(b"RIFF"), None);
        // SVG is XML text, not sniffed here.
        assert_eq!(sniff_image_mime(b"<svg xmlns=\"...\">"), None);
    }

    #[test]
    fn ensure_regular_file_accepts_regular() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("a.md");
        std::fs::write(&p, b"hi").unwrap();
        ensure_regular_file(&p).unwrap();
    }

    #[test]
    fn ensure_regular_file_rejects_directory() {
        let tmp = TempDir::new().unwrap();
        let err = ensure_regular_file(tmp.path()).unwrap_err();
        match err {
            ChanError::SpecialFile { kind, .. } => assert_eq!(kind, "directory"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_regular_file_rejects_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("real.md");
        let link = tmp.path().join("link.md");
        std::fs::write(&target, b"hi").unwrap();
        symlink(&target, &link).unwrap();
        let err = ensure_regular_file(&link).unwrap_err();
        match err {
            ChanError::SpecialFile { kind, .. } => assert_eq!(kind, "symlink"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_regular_file_rejects_unix_socket() {
        use std::os::unix::net::UnixListener;
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("s");
        let _l = UnixListener::bind(&sock).unwrap();
        let err = ensure_regular_file(&sock).unwrap_err();
        match err {
            ChanError::SpecialFile { kind, .. } => assert_eq!(kind, "socket"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_safe_strict_rejects_midpath_symlink_to_outside() {
        use std::os::unix::fs::symlink;
        let outside = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        // Backup -> outside dir.
        symlink(outside.path(), workspace.path().join("Backup")).unwrap();
        let err = resolve_safe_strict(workspace.path(), "Backup/today.md").unwrap_err();
        assert!(matches!(err, ChanError::SymlinkEscape(_)));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_safe_strict_allows_symlink_pointing_inside() {
        use std::os::unix::fs::symlink;
        let workspace = TempDir::new().unwrap();
        std::fs::create_dir(workspace.path().join("real")).unwrap();
        // alias -> ./real, both under the workspace. The strict resolve
        // doesn't reject in-workspace symlinks; the per-path lstat gate
        // in Workspace::read_text / write_text is what catches them as
        // a final-component policy.
        symlink("real", workspace.path().join("alias")).unwrap();
        resolve_safe_strict(workspace.path(), "alias/x.md").unwrap();
    }

    #[test]
    fn resolve_safe_strict_passes_normal_path() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("notes")).unwrap();
        resolve_safe_strict(tmp.path(), "notes/x.md").unwrap();
    }

    #[test]
    fn walk_workspace_filtered_skips_named_dirs_at_any_depth() {
        // node_modules at the root and again nested under web/ both
        // get pruned: the indexing walker should never descend into
        // them. .git stays hardcoded in the unfiltered walk, so we
        // confirm the filter is additive, not replacing.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("notes")).unwrap();
        std::fs::write(tmp.path().join("notes/a.md"), b"a").unwrap();
        std::fs::create_dir_all(tmp.path().join("node_modules/pkg")).unwrap();
        std::fs::write(tmp.path().join("node_modules/pkg/README.md"), b"junk").unwrap();
        std::fs::create_dir_all(tmp.path().join("web/node_modules/x")).unwrap();
        std::fs::write(tmp.path().join("web/node_modules/x/README.md"), b"junk").unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(tmp.path().join(".git/HEAD"), b"junk").unwrap();
        let filter = WalkFilter::new(["node_modules"]);
        let names: Vec<_> = walk_workspace_filtered(tmp.path(), &filter)
            .map(|e| rel_path_text(e.path().strip_prefix(tmp.path()).unwrap()))
            .collect();
        assert!(names.iter().any(|n| n == "notes/a.md"));
        assert!(!names.iter().any(|n| n.contains("node_modules")));
        assert!(!names.iter().any(|n| n.contains(".git")));
    }

    #[test]
    fn scoped_walk_only_descends_configured_dir_targeted_by_negation() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!/vendor/keep.md\n").unwrap();
        for path in [
            "vendor/keep.md",
            "vendor/drop.md",
            "target/deep/noise.md",
            "notes/visible.md",
        ] {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["target", "vendor"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(paths.iter().any(|path| path == "vendor/keep.md"));
        assert!(
            !paths.iter().any(|path| path.starts_with("target/")),
            "vendor-specific negation widened unrelated configured target/: {paths:?}"
        );
    }

    #[test]
    fn scoped_walk_prunes_when_the_negation_prefix_is_escaped() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!/vendor\\ libs/keep.md\n").unwrap();
        for path in [
            "vendor libs/keep.md",
            "target/deep/noise.md",
            "notes/visible.md",
        ] {
            let path = tmp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["target", "vendor libs"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(paths.iter().any(|path| path == "vendor libs/keep.md"));
        assert!(
            !paths.iter().any(|path| path.starts_with("target/")),
            "escaped negation prefix widened unrelated configured target/: {paths:?}"
        );
    }

    #[test]
    fn scoped_walk_descends_for_basename_negation_that_applies_anywhere() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!keep.md\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("vendor")).unwrap();
        std::fs::write(tmp.path().join("vendor/keep.md"), b"x").unwrap();
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["vendor"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(paths.iter().any(|path| path == "vendor/keep.md"));
    }

    #[test]
    fn scoped_walk_descends_for_unanchored_directory_negation() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "!keep/\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("vendor/keep")).unwrap();
        std::fs::write(tmp.path().join("vendor/keep/file.md"), b"x").unwrap();
        let policy = IndexScopePolicy::new(
            tmp.path().to_path_buf(),
            crate::WorkspaceGeneration::INITIAL,
            WalkFilter::new(["vendor"]),
        )
        .unwrap();

        let paths: Vec<String> = walk_workspace_scoped(tmp.path(), &policy)
            .map(|entry| rel_path_text(entry.path().strip_prefix(tmp.path()).unwrap()))
            .collect();

        assert!(
            paths.iter().any(|path| path == "vendor/keep/file.md"),
            "unanchored directory negation should widen configured pruning: {paths:?}"
        );
    }

    #[test]
    fn directory_negation_prefix_distinguishes_leading_anchor() {
        let base = Path::new("workspace");
        assert_eq!(
            gitignore_whitelist_prefix(base, "!keep/"),
            Some(base.to_path_buf())
        );
        assert_eq!(
            gitignore_whitelist_prefix(base, "!/keep/"),
            Some(base.join("keep"))
        );
    }

    #[test]
    fn escaped_literal_component_still_extends_prefix() {
        let base = Path::new("workspace");
        assert_eq!(
            gitignore_whitelist_prefix(base, r"!/vendor\ libs/keep.md"),
            Some(base.join("vendor libs").join("keep.md"))
        );
        assert_eq!(
            gitignore_whitelist_prefix(base, r"!/vendor\"),
            Some(base.to_path_buf())
        );
        assert_eq!(
            gitignore_whitelist_prefix(base, "!/ven*dor/keep.md"),
            Some(base.to_path_buf())
        );
    }

    #[test]
    fn walk_filter_is_case_insensitive_on_dir_basename() {
        // Same dir name with different casing matches the filter.
        // Defensive: macOS' default volume is case-insensitive, so a
        // user-visible "Node_Modules" should not slip through.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("Node_Modules/pkg")).unwrap();
        std::fs::write(tmp.path().join("Node_Modules/pkg/README.md"), b"junk").unwrap();
        let filter = WalkFilter::new(["node_modules"]);
        let count = walk_workspace_filtered(tmp.path(), &filter)
            .filter(|e| e.file_type().is_file())
            .count();
        assert_eq!(count, 0);
    }

    #[cfg(unix)]
    #[test]
    fn walk_workspace_drops_symlinks_and_special_files() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("note.md"), b"hi").unwrap();
        symlink("note.md", tmp.path().join("alias.md")).unwrap();
        let _l = UnixListener::bind(tmp.path().join("sock")).unwrap();
        let names: Vec<_> = walk_workspace(tmp.path())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"note.md".to_string()));
        assert!(!names.contains(&"alias.md".to_string()));
        assert!(!names.contains(&"sock".to_string()));
    }

    #[test]
    fn semantic_write_budget_keeps_legacy_text_editable_without_growth() {
        assert_eq!(semantic_write_budget(None), crate::TEXT_WRITE_LIMIT);
        assert_eq!(
            semantic_write_budget(Some(crate::TEXT_WRITE_LIMIT - 1)),
            crate::TEXT_WRITE_LIMIT
        );
        assert_eq!(
            semantic_write_budget(Some(crate::TEXT_WRITE_LIMIT + 1)),
            crate::TEXT_WRITE_LIMIT + 1
        );
    }

    #[test]
    #[cfg(unix)]
    fn read_link_contents_keeps_targets_inert_and_sandboxed() {
        let (_cfg, root, workspace) = workspace_fixture();
        let outside = TempDir::new().unwrap();
        let target = outside.path().join("missing");
        std::os::unix::fs::symlink(&target, root.path().join("link")).unwrap();
        assert_eq!(workspace.read_link_contents("link").unwrap(), target);
        assert!(workspace.read("link").is_err());
        assert!(matches!(
            workspace.read_link_contents("../escape"),
            Err(ChanError::PathEscape)
        ));
        workspace.write_bytes("regular.txt", b"ordinary").unwrap();
        assert!(workspace.read_link_contents("regular.txt").is_err());
    }

    #[test]
    fn exclusive_byte_publication_never_replaces_an_existing_file() {
        let root = TempDir::new().unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        atomic_create_in(&dir, Path::new("image.png"), b"first", 64, false).unwrap();
        let error =
            atomic_create_in(&dir, Path::new("image.png"), b"second", 64, false).unwrap_err();
        assert!(matches!(error, ChanError::PathAlreadyExists(_)));
        assert_eq!(
            std::fs::read(root.path().join("image.png")).unwrap(),
            b"first"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn exclusive_byte_publication_cleans_up_invalid_or_oversized_payloads() {
        let root = TempDir::new().unwrap();
        let dir =
            cap_std::fs::Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        assert!(atomic_create_in(&dir, Path::new("bad.md"), &[0xff], 64, true).is_err());
        assert!(matches!(
            atomic_create_in(&dir, Path::new("large.png"), b"123", 2, false),
            Err(ChanError::WriteTooLarge { .. })
        ));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn create_bytes_keeps_the_workspace_sandbox_and_text_gate() {
        let (_cfg, root, workspace) = workspace_fixture();
        assert!(matches!(
            workspace.create_bytes("../escape.png", b"bytes"),
            Err(ChanError::PathEscape)
        ));
        assert!(workspace.create_bytes("bad.md", &[0xff]).is_err());
        workspace.create_dir("occupied").unwrap();
        assert!(matches!(
            workspace.create_bytes("occupied", b"bytes"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        workspace.create_bytes("images/one.png", b"first").unwrap();
        assert!(matches!(
            workspace.create_bytes("images/one.png", b"second"),
            Err(ChanError::PathAlreadyExists(_))
        ));
        assert_eq!(workspace.read("images/one.png").unwrap(), b"first");
        assert_eq!(
            std::fs::read_dir(root.path().join("images"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn atomic_stream_limit_error_leaves_no_target_or_temp() {
        let (_cfg, root, workspace) = workspace_fixture();
        let too_large = vec![b'x'; semantic_write_budget(None) as usize + 1];

        let err = workspace
            .write_atomic_stream("too-large.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(&too_large)
            })
            .unwrap_err();

        assert!(matches!(err, ChanError::WriteTooLarge { kind: "text", .. }));
        assert!(!root.path().join("too-large.md").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    /// A staged write publishes nothing until its commit, which may run on
    /// another thread: the target keeps its text meanwhile, and the commit
    /// renames the temporary over it.
    #[test]
    fn a_staged_stream_publishes_only_at_its_commit() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        std::fs::write(root.path().join("notes/a.md"), "old").unwrap();
        let staged = workspace
            .stage_atomic_stream("notes/a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"new")
            })
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/a.md")).unwrap(),
            "old"
        );
        let committed = std::thread::spawn({
            let workspace = std::sync::Arc::clone(&workspace);
            move || workspace.commit_staged(staged)
        })
        .join()
        .unwrap()
        .unwrap();
        let Committed::Written { stat, .. } = &committed else {
            panic!("the commit was not confirmed: {committed:?}");
        };
        assert_eq!(stat.size, 3);
        assert_eq!(
            std::fs::read_to_string(root.path().join("notes/a.md")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_dir(root.path().join("notes"))
                .unwrap()
                .count(),
            1
        );
    }

    /// A staged write that is dropped, or whose feed fails, leaves the
    /// target as it was and no temporary.
    #[test]
    fn a_staged_stream_dropped_or_refused_leaves_the_target_and_no_temp() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::write(root.path().join("a.md"), "old").unwrap();
        let staged = workspace
            .stage_atomic_stream("a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"new")
            })
            .unwrap();
        drop(staged);
        let err = workspace
            .stage_atomic_stream("a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"partial")?;
                Err(ChanError::Cancelled)
            })
            .unwrap_err();
        assert!(matches!(err, ChanError::Cancelled));
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.md")).unwrap(),
            "old"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    /// A staged write committed create-only takes its name only where
    /// nothing has it: a file another program put at the path after the
    /// body was staged keeps its name and its bytes, the commit is the write
    /// conflict naming that file's time with nothing published, and no
    /// temporary is left. With nothing at the path, the same commit
    /// publishes the file.
    #[test]
    fn a_create_only_commit_keeps_a_file_put_at_its_path_after_staging() {
        let (_cfg, root, workspace) = workspace_fixture();
        let staged = workspace
            .stage_atomic_stream("taken.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"mine")
            })
            .unwrap();
        std::fs::write(root.path().join("taken.md"), "theirs").unwrap();
        let theirs = workspace.stat("taken.md").unwrap().mtime_ns;
        let refused = match workspace.commit_staged_create_only(staged) {
            Err(WriteFailure {
                error: ChanError::WriteConflict { current_mtime_ns },
                published: Published::No,
            }) => Ok(current_mtime_ns),
            other => Err(format!("{other:?}")),
        };
        let free = workspace
            .stage_atomic_stream("free.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"mine")
            })
            .unwrap();
        let created = match workspace.commit_staged_create_only(free) {
            Ok(Committed::Written { stat, .. }) => Ok(stat.size),
            other => Err(format!("{other:?}")),
        };
        assert_eq!(
            (
                refused,
                std::fs::read_to_string(root.path().join("taken.md")).unwrap(),
                created,
                std::fs::read_to_string(root.path().join("free.md")).unwrap(),
                std::fs::read_dir(root.path()).unwrap().count(),
            ),
            (
                Ok(theirs),
                "theirs".to_string(),
                Ok(4),
                "mine".to_string(),
                2
            ),
            "(the taken path's commit, its file, the free path's commit, its file, the entries)"
        );
    }

    /// A staged commit's one look after its publication keeps the handle of
    /// the file the write made, with that file's stat, and the file holds
    /// exactly the written bytes: one byte more, one byte less, or as many
    /// other bytes are not what it holds.
    #[test]
    fn a_staged_commit_keeps_the_written_file_which_holds_only_its_exact_bytes() {
        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::write(root.path().join("a.md"), "old").unwrap();
        let staged = workspace
            .stage_atomic_stream("a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"written")
            })
            .unwrap();
        let (stat, held) = match workspace.commit_staged(staged) {
            Ok(Committed::Written {
                stat,
                held: Some(held),
            }) => (stat, held),
            other => panic!("the commit kept no written file: {other:?}"),
        };
        let bodies: [&[u8]; 4] = [b"written", b"writtenx", b"writte", b"WRITTEN"];
        assert_eq!(
            (stat, bodies.map(|body| held.holds(body))),
            (workspace.stat("a.md").unwrap(), [true, false, false, false]),
            "(the look's stat, whether the file holds the written bytes, one byte more, \
             one byte less, as many other bytes)"
        );
    }

    /// The written file is held by node, length and modification time, which
    /// a rewrite in place of equal length with its time put back keeps, so
    /// only its bytes and its change time tell: such a rewrite before the
    /// look (at the folder's sync after the publication) leaves other bytes,
    /// and one after it that writes the written bytes again moves the change
    /// time. Neither is the written file holding its bytes.
    #[cfg(unix)]
    #[test]
    fn a_written_file_does_not_hold_bytes_rewritten_in_place_with_their_mtime_put_back() {
        use super::durability_hooks::{self, Op};
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;

        /// Write `bytes` over `path` in place, from its start, and put the
        /// modification time it had back.
        fn rewrite_in_place(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            let modified = std::fs::metadata(path)?.modified()?;
            let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
            file.write_all(bytes)?;
            file.set_modified(modified)
        }

        let (_cfg, root, workspace) = workspace_fixture();
        std::fs::create_dir(root.path().join("notes")).unwrap();
        let target = root.path().join("notes/a.md");
        std::fs::write(&target, "old").unwrap();
        let stage = || {
            workspace
                .stage_atomic_stream("notes/a.md", AtomicWriteKind::Text, |sink| {
                    sink.write_chunk(b"written")
                })
                .unwrap()
        };
        let held = |committed: std::result::Result<Committed, WriteFailure>| match committed {
            Ok(Committed::Written {
                held: Some(held), ..
            }) => held,
            other => panic!("the commit kept no written file: {other:?}"),
        };

        let staged = stage();
        let (on, folder) = (
            std::thread::current().id(),
            durability_hooks::node(&root.path().join("notes")).unwrap(),
        );
        let synced = AtomicBool::new(false);
        let rewritten = target.clone();
        let observer = durability_hooks::observe(move |op| match op {
            Op::SyncDir(dir)
                if *dir == folder
                    && std::thread::current().id() == on
                    && !synced.swap(true, Ordering::SeqCst) =>
            {
                rewrite_in_place(&rewritten, b"WRITTEN")
            }
            _ => Ok(()),
        });
        let before_look = held(workspace.commit_staged(staged));
        drop(observer);
        let other_bytes = (
            before_look.holds(b"written"),
            std::fs::read_to_string(&target).unwrap(),
        );

        let staged = stage();
        let changed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let _hook = crate::rooted_fs::written_look_hooks::after_look(
            &workspace.root().join("notes/a.md"),
            {
                let (target, changed) = (target.clone(), std::sync::Arc::clone(&changed));
                move || {
                    let ctime = |path: &Path| {
                        let meta = std::fs::metadata(path).unwrap();
                        (meta.ctime(), meta.ctime_nsec())
                    };
                    let before = ctime(&target);
                    crate::workspace::wait_until_writes_are_stamped_after(&target);
                    rewrite_in_place(&target, b"written").unwrap();
                    *changed.lock().unwrap() = Some(ctime(&target) != before);
                }
            },
        );
        let after_look = held(workspace.commit_staged(staged));
        let same_bytes = (
            after_look.holds(b"written"),
            std::fs::read_to_string(&target).unwrap(),
            *changed.lock().unwrap(),
        );

        assert_eq!(
            (other_bytes, same_bytes),
            (
                (false, "WRITTEN".to_string()),
                (false, "written".to_string(), Some(true))
            ),
            "((holds before the look's rewrite, the file), (holds after the look's \
             rewrite of the written bytes, the file, its change time moved))"
        );
    }

    /// A file another program renames over the name between the
    /// publication and the commit's one look (at the folder's sync) is not
    /// the written file: the commit answers that file's stat, from the one
    /// handle its look opened, and holds no file, even where the written
    /// file is put back at the name right after the look.
    #[cfg(unix)]
    #[test]
    fn a_staged_commit_holds_no_file_where_another_took_the_name_before_its_look() {
        use super::durability_hooks::{self, Op};

        let (_cfg, root, workspace) = workspace_fixture();
        let notes = root.path().join("notes");
        std::fs::create_dir(&notes).unwrap();
        let (target, aside, theirs) = (
            notes.join("a.md"),
            root.path().join("a.aside"),
            root.path().join("theirs.md"),
        );
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&theirs, "theirs").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&theirs)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3_600))
            .unwrap();
        let their_stat = {
            let meta = std::fs::metadata(&theirs).unwrap();
            let modified = meta.modified().unwrap();
            let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
            (meta.len(), i64::try_from(since.as_nanos()).ok())
        };
        let staged = workspace
            .stage_atomic_stream("notes/a.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(b"written")
            })
            .unwrap();
        let (on, folder) = (
            std::thread::current().id(),
            durability_hooks::node(&notes).unwrap(),
        );
        let synced = AtomicBool::new(false);
        let _observer = durability_hooks::observe({
            let (target, aside, theirs) = (target.clone(), aside.clone(), theirs.clone());
            move |op| match op {
                Op::SyncDir(dir)
                    if *dir == folder
                        && std::thread::current().id() == on
                        && !synced.swap(true, Ordering::SeqCst) =>
                {
                    std::fs::rename(&target, &aside)?;
                    std::fs::rename(&theirs, &target)
                }
                _ => Ok(()),
            }
        });
        let _hook = crate::rooted_fs::written_look_hooks::after_look(
            &workspace.root().join("notes/a.md"),
            {
                let (target, aside) = (target.clone(), aside.clone());
                move || std::fs::rename(aside, target).unwrap()
            },
        );

        let answer = match workspace.commit_staged(staged) {
            Ok(Committed::Written { stat, held }) => {
                Ok(((stat.size, stat.mtime_ns), held.is_some()))
            }
            other => Err(format!("{other:?}")),
        };

        assert_eq!(
            (answer, std::fs::read_to_string(&target).unwrap()),
            (Ok((their_stat, false)), "written".to_string()),
            "((the look's size and time, whether it held a file), the file at the name)"
        );
    }

    /// Once the publication call returned success, a failed sync of the
    /// file's folder is a publication that cannot be confirmed, the file at
    /// its name; a publication call that fails without telling may have
    /// left the write at the name, and the commit is that failure.
    #[cfg(unix)]
    #[test]
    fn a_staged_commit_reports_whether_its_publication_call_returned() {
        use super::durability_hooks::{self, Op};

        let (_cfg, root, workspace) = workspace_fixture();
        let notes = root.path().join("notes");
        std::fs::create_dir(&notes).unwrap();
        std::fs::write(notes.join("a.md"), "old").unwrap();
        let stage = |body: &'static [u8]| {
            workspace
                .stage_atomic_stream("notes/a.md", AtomicWriteKind::Text, move |sink| {
                    sink.write_chunk(body)
                })
                .unwrap()
        };
        let read = || std::fs::read_to_string(notes.join("a.md")).unwrap();

        let staged = stage(b"synced");
        let fault = published_dir_sync_faults::fail_next(&notes).unwrap();
        let unsynced = match workspace.commit_staged(staged) {
            Ok(Committed::Unconfirmed { error }) => Ok(error.to_string()),
            other => Err(format!("{other:?}")),
        };
        drop(fault);
        let after_sync = read();

        let staged = stage(b"refused");
        let (on, folder) = (
            std::thread::current().id(),
            durability_hooks::node(&notes).unwrap(),
        );
        let failing = durability_hooks::observe(move |op| match op {
            Op::Publish { dir, .. } if *dir == folder && std::thread::current().id() == on => {
                Err(std::io::Error::other("injected publication failure"))
            }
            _ => Ok(()),
        });
        let unpublished = match workspace.commit_staged(staged) {
            Err(WriteFailure { error, published }) => Ok((error.to_string(), published)),
            other => Err(format!("{other:?}")),
        };
        drop(failing);

        assert!(
            matches!(&unsynced, Ok(error) if error.contains("injected directory sync failure")),
            "{unsynced:?}"
        );
        assert!(
            matches!(
                &unpublished,
                Ok((error, Published::Unknown)) if error.contains("injected publication failure")
            ),
            "{unpublished:?}"
        );
        assert_eq!(
            (after_sync, read()),
            ("synced".to_string(), "synced".to_string()),
            "(the file after the unsynced commit, after the failed publication call)"
        );
    }

    /// A compare-and-swap write that expects no file creates one only where
    /// none is: a file another program puts at the path after the write's
    /// last look and before its rename keeps its name and its bytes, the
    /// write is the conflict naming that file's time, and no temporary is
    /// left.
    #[test]
    fn a_write_expecting_no_file_never_replaces_one_put_there_before_its_rename() {
        let (_cfg, root, workspace) = workspace_fixture();
        let file = root.path().join("a.md");
        let _hook =
            crate::workspace::cas_write_hooks::before_publish(&workspace.root().join("a.md"), {
                let file = file.clone();
                move || std::fs::write(&file, "theirs").unwrap()
            });
        let written = match workspace.write_text_if_unchanged("a.md", None, None, "mine") {
            Err(ChanError::WriteConflict { current_mtime_ns }) => Ok(current_mtime_ns),
            other => Err(format!("{other:?}")),
        };
        assert_eq!(
            (
                written,
                std::fs::read_to_string(&file).unwrap(),
                std::fs::read_dir(root.path()).unwrap().count(),
            ),
            (
                Ok(workspace.stat("a.md").unwrap().mtime_ns),
                "theirs".to_string(),
                1
            ),
            "(the write, the file, the entries)"
        );
    }

    #[test]
    fn atomic_stream_feed_error_leaves_no_target_or_temp() {
        let (_cfg, root, workspace) = workspace_fixture();

        let err = workspace
            .write_atomic_stream("cancelled.bin", AtomicWriteKind::Bytes, |sink| {
                sink.write_chunk(b"partial")?;
                Err(ChanError::Cancelled)
            })
            .unwrap_err();

        assert!(matches!(err, ChanError::Cancelled));
        assert!(!root.path().join("cancelled.bin").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn atomic_text_stream_accepts_split_utf8_code_point() {
        let (_cfg, _root, workspace) = workspace_fixture();
        let body = "a\u{20ac}z".as_bytes();

        let stat = workspace
            .write_atomic_stream("split.md", AtomicWriteKind::Text, |sink| {
                sink.write_chunk(&body[..2])?;
                sink.write_chunk(&body[2..])?;
                Ok(())
            })
            .unwrap();

        assert_eq!(stat.size, body.len() as u64);
        assert_eq!(workspace.read_text("split.md").unwrap(), "a\u{20ac}z");
    }

    #[test]
    fn bounded_binary_reader_emits_fixed_size_chunks() {
        let (_cfg, root, workspace) = workspace_fixture();
        let size = BINARY_STREAM_CHUNK_SIZE * 2 + 17;
        std::fs::write(root.path().join("large.bin"), vec![0x5a; size]).unwrap();

        let mut reader = workspace.read_bytes_bounded("large.bin").unwrap();
        assert_eq!(reader.stat().size, size as u64);
        let chunks: Vec<Vec<u8>> = reader.by_ref().collect::<crate::Result<_>>().unwrap();

        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![BINARY_STREAM_CHUNK_SIZE, BINARY_STREAM_CHUNK_SIZE, 17]
        );
        assert!(chunks
            .iter()
            .all(|chunk| chunk.len() <= BINARY_STREAM_CHUNK_SIZE));
    }

    #[test]
    fn bounded_slice_reader_is_byte_exact_and_reports_its_window() {
        let (_cfg, root, workspace) = workspace_fixture();
        // Position-dependent pattern: any off-by-one in seek or clamp
        // produces bytes that cannot match the expected slice.
        let source: Vec<u8> = (0..BINARY_STREAM_CHUNK_SIZE * 2 + 311)
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(root.path().join("sliced.bin"), &source).unwrap();

        let start = BINARY_STREAM_CHUNK_SIZE as u64 - 7;
        let len = BINARY_STREAM_CHUNK_SIZE as u64 + 19;
        let mut reader = workspace
            .read_bytes_bounded_slice("sliced.bin", start, len)
            .unwrap();
        assert_eq!(reader.stat().size, source.len() as u64);
        assert_eq!(reader.slice(), (start, len));

        let streamed: Vec<u8> = reader
            .by_ref()
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(
            streamed,
            source[start as usize..(start + len) as usize],
            "slice reader must stream exactly the requested window"
        );
    }

    #[test]
    fn bounded_slice_reader_clamps_past_eof_windows() {
        let (_cfg, root, workspace) = workspace_fixture();
        let source: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(root.path().join("clamped.bin"), &source).unwrap();

        // Tail window with an oversized length clamps to EOF.
        let mut tail = workspace
            .read_bytes_bounded_slice("clamped.bin", 1000, u64::MAX)
            .unwrap();
        assert_eq!(tail.slice(), (1000, 24));
        let streamed: Vec<u8> = tail
            .by_ref()
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(streamed, source[1000..]);

        // Start past EOF clamps to an empty window and streams nothing.
        let mut empty = workspace
            .read_bytes_bounded_slice("clamped.bin", 4096, 10)
            .unwrap();
        assert_eq!(empty.slice(), (1024, 0));
        assert_eq!(empty.by_ref().count(), 0);
    }

    #[test]
    fn bounded_reader_reads_lazily_instead_of_buffering_ahead() {
        // Reads happen on the caller's thread. Truncating after open but before the first pull must report the shortfall instead of returning buffered bytes.
        let (_cfg, root, workspace) = workspace_fixture();
        let size = BINARY_STREAM_CHUNK_SIZE * 4;
        let path = root.path().join("lazy.bin");
        std::fs::write(&path, vec![0x5a; size]).unwrap();

        let mut reader = workspace.read_bytes_bounded("lazy.bin").unwrap();
        assert_eq!(reader.slice(), (0, size as u64));

        // Nothing has been pulled yet, so nothing has been read yet.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();

        match reader.next() {
            Some(Err(ChanError::Io(message))) => assert!(
                message.contains("file shortened during bounded read"),
                "unexpected error: {message}"
            ),
            other => panic!("a lazy reader must observe the truncation, got {other:?}"),
        }
    }

    #[test]
    fn workspace_path_classification_and_writability_share_one_stat_shape() {
        let (_cfg, root, workspace) = workspace_fixture();
        assert!(matches!(
            workspace.classify_workspace_path("new.md").unwrap(),
            WorkspacePath::Missing
        ));

        std::fs::write(root.path().join("note.md"), "hello").unwrap();
        std::fs::create_dir(root.path().join("notes")).unwrap();

        let regular = workspace.classify_workspace_path("note.md").unwrap();
        let stat = match regular {
            WorkspacePath::Regular(stat) => stat,
            other => panic!("expected regular file, got {other:?}"),
        };
        assert_eq!(stat.size, 5);
        assert_eq!(
            workspace.ensure_writable("note.md").unwrap().stat,
            Some(stat)
        );
        assert_eq!(workspace.ensure_writable("new.md").unwrap().stat, None);
        assert!(matches!(
            workspace.classify_workspace_path("notes").unwrap(),
            WorkspacePath::Directory(_)
        ));
        assert!(matches!(
            workspace.ensure_writable("notes").unwrap_err(),
            ChanError::SpecialFile { .. }
        ));
        assert!(matches!(
            workspace.classify_workspace_path("../escape").unwrap_err(),
            ChanError::PathEscape
        ));
    }

    /// On Unix `\` is an ordinary character of a name, so a file may be
    /// called `a\b.md`. Every surface carries it as that name: one that sent
    /// `a/b.md` would name a different file, which no store could read.
    #[cfg(unix)]
    mod backslash_name {
        use super::*;
        use crate::workspace::SearchOpts;

        const ROOT_NAME: &str = "a\\b.md";
        const NESTED_NAME: &str = "dir/a\\b.md";
        /// A real file at the path the rewritten spelling would name.
        const TWIN_NAME: &str = "a/b.md";

        fn fixture() -> (TempDir, TempDir, std::sync::Arc<crate::Workspace>) {
            let (cfg, root, workspace) = workspace_fixture();
            std::fs::write(root.path().join(ROOT_NAME), "# Root\n\nrootslashword\n").unwrap();
            std::fs::create_dir(root.path().join("dir")).unwrap();
            std::fs::write(
                root.path().join(NESTED_NAME),
                "# Nested\n\nnestedslashword\n",
            )
            .unwrap();
            (cfg, root, workspace)
        }

        fn add_twin(root: &Path) {
            std::fs::create_dir(root.join("a")).unwrap();
            std::fs::write(root.join(TWIN_NAME), "# Twin\n\ntwinword\n").unwrap();
        }

        fn file_paths(entries: &[TreeEntry]) -> Vec<String> {
            let mut paths: Vec<String> = entries
                .iter()
                .filter(|entry| !entry.is_dir)
                .map(|entry| entry.path.clone())
                .collect();
            paths.sort();
            paths
        }

        fn hits(workspace: &crate::Workspace, word: &str) -> Vec<String> {
            let opts = SearchOpts {
                mode: crate::SearchMode::Bm25,
                ..SearchOpts::default()
            };
            let mut paths: Vec<String> = workspace
                .search(word, &opts)
                .unwrap()
                .hits
                .into_iter()
                .map(|hit| hit.path)
                .collect();
            paths.sort();
            paths.dedup();
            paths
        }

        #[test]
        fn a_backslash_name_walks_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            let listed: Vec<String> = workspace
                .list("dir")
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            assert_eq!(listed, ["a\\b.md"], "one-level listing");

            for (surface, tree) in [
                ("tree", workspace.list_tree().unwrap()),
                (
                    "scoped tree",
                    workspace.list_tree_filtered_unified().unwrap(),
                ),
            ] {
                assert_eq!(file_paths(&tree), [ROOT_NAME, NESTED_NAME], "{surface}");
            }
            for (surface, tree) in [
                (
                    "prefix tree",
                    workspace.list_tree_prefix_unified("dir").unwrap(),
                ),
                (
                    "scoped prefix tree",
                    workspace.list_tree_prefix_filtered_unified("dir").unwrap(),
                ),
            ] {
                assert_eq!(file_paths(&tree), [NESTED_NAME], "{surface}");
            }
        }

        #[test]
        fn a_backslash_name_is_searched_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            workspace.reindex(None).unwrap();
            assert_eq!(hits(&workspace, "rootslashword"), [ROOT_NAME]);
            assert_eq!(hits(&workspace, "nestedslashword"), [NESTED_NAME]);
            let mut indexed = workspace.indexed_paths().unwrap();
            indexed.sort();
            assert_eq!(indexed, [ROOT_NAME, NESTED_NAME]);
        }

        #[test]
        fn a_backslash_name_is_graphed_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            workspace.reindex(None).unwrap();
            assert_eq!(
                workspace.graph().unwrap().files().unwrap(),
                [ROOT_NAME, NESTED_NAME]
            );
        }

        #[test]
        fn reconcile_indexes_a_backslash_name_beside_its_slash_twin() {
            let (_cfg, root, workspace) = fixture();
            add_twin(root.path());
            let report = workspace.reconcile().unwrap();
            assert_eq!(report.failed, Vec::<String>::new(), "failed");
            assert_eq!(report.upserted, [TWIN_NAME, ROOT_NAME, NESTED_NAME]);
            assert_eq!(hits(&workspace, "twinword"), [TWIN_NAME]);
            assert_eq!(hits(&workspace, "rootslashword"), [ROOT_NAME]);
            assert_eq!(
                workspace.graph().unwrap().files().unwrap(),
                [TWIN_NAME, ROOT_NAME, NESTED_NAME]
            );
        }

        #[test]
        fn a_backslash_name_is_reported_as_itself() {
            let (_cfg, _root, workspace) = fixture();
            let mut reported: Vec<String> = workspace
                .report()
                .unwrap()
                .files
                .into_iter()
                .map(|file| file.path)
                .collect();
            reported.sort();
            assert_eq!(reported, [ROOT_NAME, NESTED_NAME]);
        }

        /// An excluded directory `a` excludes what is inside a directory
        /// named `a`, never a file whose own name starts `a\`.
        #[test]
        fn scope_policy_reads_a_backslash_name_as_one_name() {
            let (_cfg, _root, workspace) = fixture();
            workspace.set_excluded_dirs(vec!["a".to_string()]).unwrap();

            assert_eq!(
                file_paths(&workspace.list_tree_filtered_unified().unwrap()),
                [ROOT_NAME, NESTED_NAME],
                "scoped tree"
            );
            assert_eq!(
                file_paths(&workspace.list_tree_prefix_filtered_unified("dir").unwrap()),
                [NESTED_NAME],
                "scoped prefix tree"
            );
            let bootstrap = workspace.bootstrap().unwrap();
            let names: Vec<&str> = bootstrap.files.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, [ROOT_NAME], "bootstrap files");
            let dir = bootstrap.dirs.iter().find(|d| d.name == "dir").unwrap();
            assert_eq!(dir.subtree.files, 1, "bootstrap subtree of dir");
            let mut reported: Vec<String> = workspace
                .report()
                .unwrap()
                .files
                .into_iter()
                .map(|file| file.path)
                .collect();
            reported.sort();
            assert_eq!(reported, [ROOT_NAME, NESTED_NAME], "report");
        }

        #[test]
        fn removing_a_backslash_name_keeps_its_slash_twin() {
            let (_cfg, root, workspace) = fixture();
            add_twin(root.path());
            workspace.reconcile().unwrap();
            workspace.remove(ROOT_NAME).unwrap();
            assert_eq!(hits(&workspace, "twinword"), [TWIN_NAME]);
            assert!(workspace
                .graph()
                .unwrap()
                .files()
                .unwrap()
                .contains(&TWIN_NAME.to_string()));
        }

        #[test]
        fn a_backslash_directory_moves_into_its_slash_twin() {
            let (_cfg, root, workspace) = fixture();
            std::fs::create_dir(root.path().join("x\\y")).unwrap();
            std::fs::write(root.path().join("x\\y/f.md"), "f").unwrap();
            std::fs::create_dir_all(root.path().join("x/y/z")).unwrap();
            let moved = workspace.rename("x\\y", "x/y/z/x\\y");
            assert!(moved.is_ok(), "{moved:?}");
            assert!(root.path().join("x/y/z/x\\y/f.md").is_file());
        }

        #[test]
        fn a_standalone_start_directory_keeps_a_backslash_name() {
            let root = TempDir::new().unwrap();
            let start = root.path().join("a\\b");
            std::fs::create_dir(&start).unwrap();
            let mini = crate::MiniWorkspace::open(root.path(), &start, 1024).unwrap();
            assert_eq!(mini.start_rel(), "a\\b");
        }

        #[test]
        fn promoting_a_draft_reports_a_backslash_target_as_itself() {
            let (_cfg, root, workspace) = workspace_fixture();
            let draft = workspace.create_draft_dir("untitled-1").unwrap();
            std::fs::write(draft.abs.join("draft.md"), b"# hello\n").unwrap();
            let report = workspace.promote_draft("untitled-1", ROOT_NAME).unwrap();
            assert_eq!(report.target_path, ROOT_NAME);
            assert!(root.path().join(ROOT_NAME).is_file());
        }
    }
}
